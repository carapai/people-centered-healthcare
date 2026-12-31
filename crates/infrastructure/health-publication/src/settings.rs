//! Facility settings at central (ADR 0067; configuration.md § Overrides; #833): a facility's or
//! district's admin sets the override points of the base packages active there, in the scope's
//! one override package (`health_configuration::overrides::package_for`).
//!
//! - [`Publications::scope_settings`] reads what the page shows: each declared point of each
//!   base package active along the scope's chain, the scope's own value, what it inherits (a
//!   facility, from its district), what is wrong with a value a newer base no longer allows, the
//!   scope's settings whose point is gone, and its pending requests.
//! - [`Publications::change_settings`] takes the admin's changes. Presentation and operational
//!   ones are applied at once: on top of the scope's latest version they are drafted, validated,
//!   approved by the admin themselves (`Lifecycle::self_approve`), signed, published as the next
//!   version and activated in the scope. Clinically visible ones become one pending
//!   [`Request`], kept in `override_request` (migration `0067_override_requests`) and audited.
//! - [`Publications::approve_override_request`] applies a request key by key on top of the
//!   scope's version then, with the requester as author and the reviewer as reviewer and
//!   approver, and publishes and activates it; [`Publications::reject_override_request`] turns
//!   it down with a reason. Whether the reviewer holds `metadata.review` and `metadata.approve`
//!   at the district or central is the caller's to check.
//!
//! Each published version is a minor bump of the one before (`1.0.0`, `1.1.0`, …), with the
//! canonical base and `minSoftware` of the version before, or of the first base package changed.

use health_configuration::activation::{
    Activation, ActivationRecord, Chain, Scope, active_set, in_effect,
};
use health_configuration::lifecycle::Stage;
use health_configuration::overrides::{
    self, OVERRIDES, Point, Request, RequestRefused, RequestStatus, Setting, SettingChange, Value,
};
use health_configuration::package::{FHIR_VERSION, MANIFEST, PACKAGE_JSON, PackageKind, Version};
use health_packages::{FORMAT_VERSIONS, Files, PublicationSigner};
use health_persistence::Transaction as _;
use health_surrealdb::SurrealTx;
use serde::Serialize;
use serde_json::{Value as Json, json};
use uuid::Uuid;

use crate::{Error, Publications, PublishedPackage, failed};

/// The scope's own setting of one point a base package active there declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopePoint {
    /// The base package.
    pub package: String,
    /// Its version active along the scope's chain.
    pub version: Version,
    /// The declaration.
    pub point: Point,
    /// The scope's own value, if it sets one.
    pub value: Option<Value>,
    /// What it inherits: its district's value, if a facility's district sets one.
    pub inherited: Option<Value>,
    /// Why the scope's value is not one the point allows now, if it is not.
    pub problem: Option<String>,
}

/// A setting of the scope whose base package or point is no longer active or declared: it can
/// only be removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Orphaned {
    /// The setting.
    pub setting: Setting,
    /// Why.
    pub problem: String,
}

/// What the Facility settings page shows of one scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSettings {
    /// The scope.
    pub scope: Scope,
    /// Its override package, once it has one.
    pub package: Option<String>,
    /// The override package's latest version, once published.
    pub version: Option<Version>,
    /// Every declared point of the base packages active there.
    pub points: Vec<ScopePoint>,
    /// Its settings whose point is gone.
    pub orphaned: Vec<Orphaned>,
    /// Its requests waiting for a reviewer, oldest first.
    pub pending: Vec<Request>,
}

/// What a change of settings did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    /// The override version published and activated with the changes applied at once, if any.
    pub published: Option<PublishedPackage>,
    /// The request the clinically visible changes wait in, if any.
    pub request: Option<Request>,
}

/// A base package active along a chain and the points it declares.
struct Base {
    package: String,
    version: Version,
    points: Vec<Point>,
}

/// The override package of a scope, as published.
struct Current {
    name: String,
    latest: Option<PublishedPackage>,
    settings: Vec<Setting>,
}

/// Who approves a new version of a scope's settings.
enum Approval<'a> {
    /// The admin who changed them: presentation and operational settings.
    Own,
    /// A district or central reviewer, of a request.
    Reviewer(&'a str),
}

fn refused(refused: &RequestRefused) -> Error {
    match refused {
        RequestRefused::Decided(_) => Error::Conflict(refused.to_string()),
        RequestRefused::Requester | RequestRefused::Incomplete => {
            Error::Invalid(refused.to_string())
        }
    }
}

impl Publications {
    async fn activation_list(&self, tx: &mut SurrealTx) -> Result<Vec<Activation>, Error> {
        tx.package_activations()
            .await
            .map_err(failed)?
            .iter()
            .map(|json| {
                serde_json::from_str::<ActivationRecord>(json)
                    .map(|r| r.activation)
                    .map_err(failed)
            })
            .collect()
    }

    async fn published_id(
        &self,
        tx: &mut SurrealTx,
        id: &str,
    ) -> Result<Option<PublishedPackage>, Error> {
        tx.published_package(id)
            .await
            .map_err(failed)?
            .map(|json| serde_json::from_str(&json).map_err(failed))
            .transpose()
    }

    /// The base packages active along `chain` now that declare override points.
    async fn bases(&self, tx: &mut SurrealTx, chain: &Chain) -> Result<Vec<Base>, Error> {
        let activations = self.activation_list(tx).await?;
        let mut bases = Vec::new();
        for (package, version) in active_set(&activations, chain, self.clock.now()) {
            let Some(published) = self
                .published_id(tx, &format!("{package}@{version}"))
                .await?
            else {
                continue;
            };
            if matches!(
                published.kind,
                PackageKind::Override | PackageKind::Language
            ) {
                continue;
            }
            let packed = self.packed(&published.digest).await?;
            let points = health_packages::overrides::points(&packed.files)?;
            if !points.is_empty() {
                bases.push(Base {
                    package,
                    version,
                    points,
                });
            }
        }
        Ok(bases)
    }

    /// The override package in effect in exactly `scope`, if any.
    async fn in_scope(&self, tx: &mut SurrealTx, scope: &Scope) -> Result<Option<String>, Error> {
        let activations = self.activation_list(tx).await?;
        for active in in_effect(&activations, self.clock.now()) {
            if &active.scope != scope {
                continue;
            }
            let id = format!("{}@{}", active.package, active.version);
            if let Some(published) = self.published_id(tx, &id).await?
                && published.kind == PackageKind::Override
            {
                return Ok(Some(published.package));
            }
        }
        Ok(None)
    }

    /// `name`'s latest published version and its settings.
    async fn current(&self, tx: &mut SurrealTx, name: String) -> Result<Current, Error> {
        let latest = self
            .published(tx, &name)
            .await?
            .into_iter()
            .max_by(|a, b| a.version.cmp(&b.version));
        let settings = match &latest {
            Some(latest) => {
                health_packages::overrides::settings(&self.packed(&latest.digest).await?.files)?
            }
            None => Vec::new(),
        };
        Ok(Current {
            name,
            latest,
            settings,
        })
    }

    /// The override package of `scope`: the one in effect there, or the one its name would be,
    /// under the country prefix of `base`, a base package's name.
    async fn scope_package(
        &self,
        tx: &mut SurrealTx,
        scope: &Scope,
        base: Option<&str>,
    ) -> Result<Option<Current>, Error> {
        let name = match self.in_scope(tx, scope).await? {
            Some(name) => Some(name),
            None => base
                .and_then(|base| base.split('.').next())
                .and_then(|prefix| overrides::package_for(prefix, scope)),
        };
        match name {
            Some(name) => Ok(Some(self.current(tx, name).await?)),
            None => Ok(None),
        }
    }

    /// The requests with `status`, oldest first.
    async fn requests(
        &self,
        tx: &mut SurrealTx,
        status: RequestStatus,
    ) -> Result<Vec<Request>, Error> {
        tx.override_requests(&status.to_string())
            .await
            .map_err(failed)?
            .iter()
            .map(|json| serde_json::from_str(json).map_err(failed))
            .collect()
    }

    /// What the Facility settings page shows of `scope`, a facility or a district on `chain`.
    pub async fn scope_settings(
        &self,
        scope: &Scope,
        chain: &Chain,
    ) -> Result<ScopeSettings, Error> {
        let mut tx = self.begin().await?;
        let bases = self.bases(&mut tx, chain).await?;
        let first = bases.first().map(|b| b.package.as_str());
        let own = self.scope_package(&mut tx, scope, first).await?;
        let inherited = match (scope, &chain.district) {
            (Scope::Facility { .. }, Some(district)) => {
                let district = Scope::District {
                    district: district.clone(),
                };
                self.scope_package(&mut tx, &district, first)
                    .await?
                    .map(|current| current.settings)
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let settings = own.as_ref().map(|c| c.settings.clone()).unwrap_or_default();
        let find = |settings: &[Setting], package: &str, key: &str| {
            settings
                .iter()
                .find(|s| s.package == package && s.key == key)
                .map(|s| s.value.clone())
        };
        let mut points = Vec::new();
        for base in &bases {
            for point in &base.points {
                let value = find(&settings, &base.package, &point.key);
                let problem = value
                    .as_ref()
                    .and_then(|value| point.check(value).err())
                    .map(|problem| problem.to_string());
                points.push(ScopePoint {
                    package: base.package.clone(),
                    version: base.version.clone(),
                    point: point.clone(),
                    value,
                    inherited: find(&inherited, &base.package, &point.key),
                    problem,
                });
            }
        }
        let orphaned = settings
            .iter()
            .filter_map(|setting| {
                let base = bases.iter().find(|b| b.package == setting.package);
                let problem = match base {
                    None => format!("{} is not active here", setting.package),
                    Some(base) if !base.points.iter().any(|p| p.key == setting.key) => format!(
                        "{}@{} declares no override point {}",
                        base.package, base.version, setting.key
                    ),
                    Some(_) => return None,
                };
                Some(Orphaned {
                    setting: setting.clone(),
                    problem,
                })
            })
            .collect();
        let pending = self
            .requests(&mut tx, RequestStatus::Pending)
            .await?
            .into_iter()
            .filter(|request| &request.scope == scope)
            .collect();
        Ok(ScopeSettings {
            scope: scope.clone(),
            package: own.as_ref().map(|c| c.name.clone()),
            version: own.and_then(|c| c.latest.map(|l| l.version)),
            points,
            orphaned,
            pending,
        })
    }

    /// `by`, the admin of `scope` (a facility or a district on `chain`), changes its settings:
    /// presentation and operational changes are published and activated at once, signed with
    /// `signer`; clinically visible ones wait in a request. A change of a point the active base
    /// packages do not declare, or to a value the point does not allow, is refused
    /// ([`Error::Invalid`]), and nothing is changed.
    pub async fn change_settings(
        &self,
        scope: &Scope,
        chain: &Chain,
        changes: &[SettingChange],
        by: &str,
        signer: &dyn PublicationSigner,
    ) -> Result<Applied, Error> {
        if changes.is_empty() {
            return Err(Error::Invalid("no change to apply".into()));
        }
        let mut tx = self.begin().await?;
        let bases = self.bases(&mut tx, chain).await?;
        let point_of = |change: &SettingChange| {
            bases
                .iter()
                .find(|b| b.package == change.package)
                .and_then(|b| b.points.iter().find(|p| p.key == change.key))
        };
        let mut problems = Vec::new();
        for change in changes {
            let Some(value) = &change.value else { continue };
            match point_of(change) {
                None => problems.push(format!(
                    "{} declares no override point {} here",
                    change.package, change.key
                )),
                Some(point) => {
                    if let Err(problem) = point.check(value) {
                        problems.push(format!("{} {}: {problem}", change.package, change.key));
                    }
                }
            }
        }
        if !problems.is_empty() {
            return Err(Error::Invalid(problems.join("; ")));
        }
        let Some(current) = self
            .scope_package(&mut tx, scope, Some(&changes[0].package))
            .await?
        else {
            return Err(Error::Invalid(format!(
                "{scope} has no override package: settings are set at a facility or a district"
            )));
        };
        let (now, later) = overrides::split(changes, |c| point_of(c).map(|p| p.class));
        drop(tx);

        let published = if now.is_empty() {
            None
        } else {
            let settings = overrides::apply(&current.settings, &now);
            if settings == current.settings {
                None
            } else {
                Some(
                    self.publish_settings(scope, &current, &settings, by, Approval::Own, signer)
                        .await?,
                )
            }
        };
        let request = if later.is_empty() {
            None
        } else {
            let request = Request {
                id: Uuid::now_v7().to_string(),
                scope: scope.clone(),
                package: current.name.clone(),
                changes: later,
                requested_by: by.to_owned(),
                requested_at: self.clock.now(),
                status: RequestStatus::Pending,
                decided_by: None,
                decided_at: None,
                reason: None,
                published: None,
            };
            let mut tx = self.begin().await?;
            self.keep_request(&mut tx, &request, by, "requested")
                .await?;
            tx.commit().await.map_err(failed)?;
            Some(request)
        };
        Ok(Applied { published, request })
    }

    /// Keeps `request`, with an audit of what `by` did to it.
    async fn keep_request(
        &self,
        tx: &mut SurrealTx,
        request: &Request,
        by: &str,
        what: &str,
    ) -> Result<(), Error> {
        let data = serde_json::to_string(request).map_err(failed)?;
        tx.put_override_request(
            &request.id,
            &request.scope.to_string(),
            &request.status.to_string(),
            &request.requested_at.to_string(),
            &data,
        )
        .await
        .map_err(failed)?;
        let changes: Vec<String> = request
            .changes
            .iter()
            .map(|c| match &c.value {
                Some(value) => format!("{} {} = {value}", c.package, c.key),
                None => format!("{} {} removed", c.package, c.key),
            })
            .collect();
        let now = self.clock.now();
        let audit = json!({
            "resourceType": "AuditEvent",
            "category": [{ "coding": [{ "system": "http://terminology.hl7.org/CodeSystem/audit-event-type", "code": "rest", "display": "Restful Operation" }] }],
            "code": { "coding": [{ "system": "urn:health:audit-event", "code": "override-request" }] },
            "action": if what == "requested" { "C" } else { "U" },
            "severity": "notice",
            "recorded": now.to_string(),
            "outcome": { "code": { "system": "http://terminology.hl7.org/CodeSystem/audit-event-outcome", "code": "0" } },
            "agent": [{ "who": { "display": by }, "requestor": true }],
            "source": { "observer": { "display": self.observer } },
            "entity": [{
                "what": { "display": format!("override request {} for {}", request.id, request.scope) },
                "detail": [
                    { "type": { "text": "change" }, "valueString": what },
                    { "type": { "text": "settings" }, "valueString": changes.join("; ") },
                    { "type": { "text": "reason" }, "valueString": request.reason.clone().unwrap_or_default() },
                ],
            }],
        });
        health_audit::append(tx, &audit).await.map_err(failed)?;
        Ok(())
    }

    /// The files of `current`'s next version, holding `settings`.
    async fn next_files(
        &self,
        current: &Current,
        settings: &[Setting],
    ) -> Result<(String, Files), Error> {
        let (version, canonical, min_software) = match &current.latest {
            Some(latest) => {
                let before = self.packed(&latest.digest).await?;
                let manifest = before
                    .contents
                    .artefacts
                    .iter()
                    .find(|a| a.path == MANIFEST)
                    .and_then(|a| a.url.clone())
                    .unwrap_or_default();
                let next = Version {
                    major: latest.version.major,
                    minor: latest.version.minor + 1,
                    patch: 0,
                    pre: None,
                };
                (
                    next,
                    manifest,
                    before.contents.package.platform.min_software.clone(),
                )
            }
            None => {
                let base = settings.first().map(|s| s.package.clone());
                let mut tx = self.begin().await?;
                let latest = match &base {
                    Some(base) => self
                        .published(&mut tx, base)
                        .await?
                        .into_iter()
                        .max_by(|a, b| a.version.cmp(&b.version)),
                    None => None,
                };
                drop(tx);
                let Some(latest) = latest else {
                    return Err(Error::Invalid(
                        "no base package is published to override".into(),
                    ));
                };
                let packed = self.packed(&latest.digest).await?;
                let base_manifest = packed
                    .contents
                    .artefacts
                    .iter()
                    .find(|a| a.path == MANIFEST)
                    .and_then(|a| a.url.clone())
                    .unwrap_or_default();
                let root = base_manifest
                    .rsplit_once("/Library/")
                    .map_or(base_manifest.as_str(), |(root, _)| root);
                (
                    Version {
                        major: 1,
                        minor: 0,
                        patch: 0,
                        pre: None,
                    },
                    format!("{root}/Library/{}-manifest", current.name),
                    packed.contents.package.platform.min_software.clone(),
                )
            }
        };
        let version_text = version.to_string();
        let format = FORMAT_VERSIONS.iter().max().copied().unwrap_or(1);
        let package = json!({
            "name": current.name, "version": version_text, "fhirVersions": [FHIR_VERSION],
            "dependencies": {}, "kind": "override",
            "platform": { "minSoftware": min_software, "formatVersion": format },
        });
        let manifest = json!({
            "resourceType": "Library", "id": "manifest",
            "title": format!("Facility settings: {}", current.name),
            "url": canonical, "version": version_text,
            "status": "active", "type": { "text": "asset-collection" },
        });
        let overrides = json!({
            "$schema": health_packages::overrides::OVERRIDES_SCHEMA,
            "settings": settings,
        });
        let pretty = |value: &Json| serde_json::to_vec_pretty(value).map_err(failed);
        Ok((
            format!("{}@{version_text}", current.name),
            Files::from([
                (PACKAGE_JSON.to_owned(), pretty(&package)?),
                (MANIFEST.to_owned(), pretty(&manifest)?),
                (OVERRIDES.to_owned(), pretty(&overrides)?),
            ]),
        ))
    }

    /// Publishes `settings` as `current`'s next version, drafted and submitted by `author`,
    /// approved as `approval` says, and activates it in `scope`. A version validation refuses is
    /// withdrawn, and its problems answered ([`Error::Invalid`]).
    async fn publish_settings(
        &self,
        scope: &Scope,
        current: &Current,
        settings: &[Setting],
        author: &str,
        approval: Approval<'_>,
        signer: &dyn PublicationSigner,
    ) -> Result<PublishedPackage, Error> {
        let (id, files) = self.next_files(current, settings).await?;
        self.draft(&files, author).await?;
        let submitted = self.submit(&id, author).await?;
        if submitted.stage != Stage::Review {
            let (_, records) = self.lifecycle(&id).await?;
            let problems: Vec<String> = records
                .iter()
                .rev()
                .find_map(|record| match &record.step {
                    health_configuration::lifecycle::Step::ValidationFailed { problems }
                    | health_configuration::lifecycle::Step::SimulationFailed { problems } => {
                        Some(problems.clone())
                    }
                    _ => None,
                })
                .unwrap_or_default();
            self.withdraw(&id, author).await?;
            return Err(Error::Invalid(format!(
                "the settings cannot be published: {}",
                problems.join("; ")
            )));
        }
        let publisher = match approval {
            Approval::Own => {
                let mut tx = self.begin().await?;
                let (mut lifecycle, revision) = self.load(&mut tx, &id).await?;
                let records = lifecycle.self_approve(author, self.clock.now())?;
                let records: Vec<_> = records
                    .into_iter()
                    .map(|record| {
                        let detail = format!(
                            "{} by the admin (ADR 0067: presentation and operational settings)",
                            if record.step == health_configuration::lifecycle::Step::Reviewed {
                                "reviewed"
                            } else {
                                "approved"
                            }
                        );
                        (record, detail)
                    })
                    .collect();
                self.save(tx, &lifecycle, Some(revision), &records).await?;
                author
            }
            Approval::Reviewer(reviewer) => {
                self.review(&id, reviewer).await?;
                self.approve(&id, reviewer).await?;
                reviewer
            }
        };
        let published = self.publish(&id, publisher, signer).await?;
        self.activate(
            &published.package,
            &published.version,
            scope.clone(),
            None,
            publisher,
            Some("Facility settings"),
        )
        .await?;
        Ok(published)
    }

    /// Every request waiting for a reviewer, oldest first.
    pub async fn pending_override_requests(&self) -> Result<Vec<Request>, Error> {
        let mut tx = self.begin().await?;
        self.requests(&mut tx, RequestStatus::Pending).await
    }

    /// Override request `id`.
    pub async fn override_request(&self, id: &str) -> Result<Request, Error> {
        let mut tx = self.begin().await?;
        self.request(&mut tx, id).await
    }

    async fn request(&self, tx: &mut SurrealTx, id: &str) -> Result<Request, Error> {
        let json = tx
            .override_request(id)
            .await
            .map_err(failed)?
            .ok_or_else(|| Error::NotFound(format!("no override request {id}")))?;
        serde_json::from_str(&json).map_err(failed)
    }

    /// `by`, a reviewer who did not ask, approves request `id` for a scope on `chain`: its
    /// changes are applied key by key on top of the scope's settings now, and published and
    /// activated, signed with `signer`.
    pub async fn approve_override_request(
        &self,
        id: &str,
        chain: &Chain,
        by: &str,
        signer: &dyn PublicationSigner,
    ) -> Result<Request, Error> {
        let mut request = self.override_request(id).await?;
        request.decidable(by).map_err(|r| refused(&r))?;
        let mut tx = self.begin().await?;
        let bases = self.bases(&mut tx, chain).await?;
        let mut problems = Vec::new();
        for change in &request.changes {
            let Some(value) = &change.value else { continue };
            let point = bases
                .iter()
                .find(|b| b.package == change.package)
                .and_then(|b| b.points.iter().find(|p| p.key == change.key));
            match point {
                None => problems.push(format!(
                    "{} declares no override point {} here any more",
                    change.package, change.key
                )),
                Some(point) => {
                    if let Err(problem) = point.check(value) {
                        problems.push(format!("{} {}: {problem}", change.package, change.key));
                    }
                }
            }
        }
        if !problems.is_empty() {
            return Err(Error::Invalid(problems.join("; ")));
        }
        let current = self.current(&mut tx, request.package.clone()).await?;
        drop(tx);
        let settings = overrides::apply(&current.settings, &request.changes);
        let published = self
            .publish_settings(
                &request.scope,
                &current,
                &settings,
                &request.requested_by,
                Approval::Reviewer(by),
                signer,
            )
            .await?;
        request
            .approve(by, &published.id, self.clock.now())
            .map_err(|r| refused(&r))?;
        let mut tx = self.begin().await?;
        self.keep_request(&mut tx, &request, by, "approved").await?;
        tx.commit().await.map_err(failed)?;
        Ok(request)
    }

    /// `by`, a reviewer who did not ask, rejects request `id` for `reason`.
    pub async fn reject_override_request(
        &self,
        id: &str,
        by: &str,
        reason: &str,
    ) -> Result<Request, Error> {
        // Read and written in one transaction, so a rejection never replaces an approval made
        // meanwhile, whose settings are already published.
        let mut tx = self.begin().await?;
        let mut request = self.request(&mut tx, id).await?;
        request
            .reject(by, reason, self.clock.now())
            .map_err(|r| refused(&r))?;
        self.keep_request(&mut tx, &request, by, "rejected").await?;
        tx.commit().await.map_err(failed)?;
        Ok(request)
    }
}
