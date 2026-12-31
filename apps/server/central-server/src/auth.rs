//! The authorization server, mounted at `/auth` (offline-auth.md; ADR 0010), and the FHIR API
//! behind it at `/fhir` (ADR 0056). Central is the identity provider of record; its routes come
//! up once the database is migrated, and answer 503 until then.

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use health_access_policy::{Label, LabelRule, NodeScope, Pdp};
use health_audit::Auditor;
use health_auth::{
    AuthConfig, AuthServer, CaregiverRoutes, Client, Credentials, OtpSendError, OtpSender,
    PhoneSignIn, SendFuture, SnapshotGate, SnapshotSigner, SnapshotVerifier, Subjects,
    SurrealAuthStore, TokenSigner, patient_layer, signed_in, subject_layer,
};
use health_consent::Confidentiality;
use health_fhir_search::Unrestricted;
use health_fhir_server::{FacilityTag, FhirServer};
use health_identity::PhoneNumber;
use health_identity::SessionPolicy;
use health_identity::snapshot::{RolePermissions, SnapshotPolicy};
use health_provisioning::{Issuer, KeyWrap, LocalKeyWrap, NodeRegistry};
use health_surrealdb::{Connection, SurrealStore};
use health_time::SystemClock;
use serde::Deserialize;
use tokio::sync::OnceCell;
use tower::ServiceExt;

/// What the authorization server needs, read at startup.
#[derive(Clone)]
pub(crate) struct AuthSettings {
    /// The issuer URL, e.g. `https://central.example/auth`.
    pub(crate) issuer: String,
    /// The signing keys: the first signs, the rest (rotated out) still verify.
    pub(crate) keys: Vec<[u8; 32]>,
    /// The pepper key that stored hashes are encrypted under (ADR 0059); empty for none.
    pub(crate) pepper: Vec<u8>,
    /// The registered clients.
    pub(crate) clients: Vec<Client>,
    /// The web client's sign-in page, if it fronts `/authorize`.
    pub(crate) login_page: Option<String>,
    /// Central's snapshot-signing keys (the active one first): with them, a session acts for
    /// one facility, chosen at sign-in (ADR 0056).
    pub(crate) snapshot_keys: Vec<[u8; 32]>,
    /// The role mappings and label rules: with them and snapshot keys, `/fhir` is mounted.
    pub(crate) policy: Option<AccessPolicy>,
    /// The NIN identifier system: with it, `/fhir` serves the client registry's operations.
    pub(crate) registry_nin_system: Option<String>,
    /// This node's short code, in the MRNs it mints.
    pub(crate) node_code: health_identifiers::ShortCode,
    /// The patient portal's phone sign-in (#111), with a portal client among `clients`.
    pub(crate) portal: Option<PortalSettings>,
    /// Payments and cashier shifts (#254), with the access policy.
    pub(crate) payments: Option<health_fhir_server::PaymentConfig>,
    /// The facilities' MTN MoMo merchant accounts (#124), with the payments.
    pub(crate) momo: Option<health_integration::mobile_money::MomoAccounts>,
    /// The facility issuing CA (#268), with its key at hand until the KMS adapter.
    pub(crate) issuing_ca: Option<Arc<health_pki::Authority>>,
    /// What wraps escrowed recovery keys (#268): the local adapter until the KMS.
    pub(crate) kms: Option<Arc<LocalKeyWrap>>,
    /// The attachment store synced attachments go to (#84), with `HEALTH_FILES_DIR`.
    pub(crate) files: Option<health_files::FsBlobStore>,
    /// The workflows central runs (#99), from the development definitions file.
    pub(crate) workflows: Option<health_fhir_server::WorkflowConfig>,
    /// Price Books and rules (#120), kept at central in the ledger's functional currency.
    pub(crate) pricing: health_fhir_server::PricingConfig,
    /// The active packages' profiles and terminology (#89), when central activates packages:
    /// writes are validated against them (tiers 3–4) and the terminology operations answer
    /// from them.
    pub(crate) definitions: Option<crate::activation::Definitions>,
    /// Pushes and snapshots the sync server takes at once (ADR 0046).
    pub(crate) sync_concurrent: usize,
}

/// The patient portal's phone sign-in.
#[derive(Debug, Clone)]
pub(crate) struct PortalSettings {
    /// The country code of national phone numbers.
    pub(crate) country_code: String,
    /// The development outbox file one-time codes are appended to (#235).
    pub(crate) otp_outbox: std::path::PathBuf,
}

/// One-time codes appended to a file, one `{phone} {code}` line each: the development and e2e
/// sender until an SMS provider is chosen (#235). Nothing reaches a phone.
struct FileOutbox(std::path::PathBuf);

impl OtpSender for FileOutbox {
    fn send<'a>(&'a self, phone: &'a PhoneNumber, code: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            use std::io::Write;
            let line = format!("{phone} {code}\n");
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.0)
                .and_then(|mut file| file.write_all(line.as_bytes()))
                .map_err(|e| OtpSendError(e.to_string()))
        })
    }
}

/// The access policy file (`HEALTH_ACCESS_POLICY_FILE`): role → permission mappings and the
/// sensitivity label rules, from the country configuration package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct AccessPolicy {
    /// Role → permission codes (`{Type|*}.{cruds}`, `break-glass`, …).
    pub(crate) roles: RolePermissions,
    /// The labels that restrict records, and the program that opens each.
    #[serde(default)]
    pub(crate) labels: Vec<LabelFile>,
    /// The roles a facility admin may grant on an edge offline (offline-auth.md § Offline user
    /// and role administration). Roles carrying a never-offline permission are refused anyway.
    #[serde(default)]
    pub(crate) locally_grantable: Vec<String>,
}

/// One label rule in the policy file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct LabelFile {
    system: String,
    code: String,
    program: String,
}

impl LabelFile {
    /// The rule as an edge's provisioning bundle carries it (#106).
    pub(crate) fn sensitive(&self) -> health_auth::SensitiveLabel {
        health_auth::SensitiveLabel {
            system: self.system.clone(),
            code: self.code.clone(),
            program: self.program.clone(),
        }
    }
}

/// What an edge's provisioning bundle carries of `policy` for offline administration: the role
/// mappings, the locally grantable roles, and the label rules central applies, so the edge
/// serving records enforces them (#106).
pub(crate) fn local_config(policy: &AccessPolicy) -> health_auth::LocalConfig {
    health_auth::LocalConfig {
        roles: policy.roles.clone(),
        grantable: policy.locally_grantable.clone(),
        labels: policy.labels.iter().map(LabelFile::sensitive).collect(),
    }
}

/// Reads the access policy file.
pub(crate) fn read_policy(path: &Path) -> Result<AccessPolicy, &'static str> {
    let text =
        std::fs::read_to_string(path).map_err(|_| "cannot read HEALTH_ACCESS_POLICY_FILE")?;
    serde_json::from_str(&text).map_err(|_| "HEALTH_ACCESS_POLICY_FILE is not a valid policy")
}

/// The development Workflow Definitions file (#99): a JSON array of definitions, each checked
/// as at publication. A definition that fails is refused, and central does not start.
pub(crate) fn read_workflows(
    path: &std::path::Path,
) -> Result<health_fhir_server::WorkflowConfig, &'static str> {
    let text =
        std::fs::read_to_string(path).map_err(|_| "cannot read HEALTH_DEV_WORKFLOW_DEFINITIONS")?;
    let definitions: Vec<health_workflow::definition::WorkflowDefinition> = serde_json::from_str(
        &text,
    )
    .map_err(|_| "HEALTH_DEV_WORKFLOW_DEFINITIONS is not an array of Workflow Definitions")?;
    tracing::warn!(
        count = definitions.len(),
        "running Workflow Definitions from a development file, not from published packages"
    );
    health_fhir_server::WorkflowConfig::new(definitions, "central").map_err(|error| {
        tracing::error!(%error, "a development Workflow Definition is refused");
        "HEALTH_DEV_WORKFLOW_DEFINITIONS holds a definition central cannot run"
    })
}

impl std::fmt::Debug for AuthSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSettings")
            .field("issuer", &self.issuer)
            .field("keys", &self.keys.len())
            .field("clients", &self.clients)
            .field("snapshot_keys", &self.snapshot_keys.len())
            .field("policy", &self.policy.is_some())
            .field("issuing_ca", &self.issuing_ca.is_some())
            .field("kms", &self.kms.is_some())
            .field("workflows", &self.workflows.is_some())
            .finish_non_exhaustive()
    }
}

/// A key file: one hex-encoded 32-byte P-256 secret per line, the active key first. Blank lines
/// and `#` comments are ignored.
/// The pepper key (ADR 0059): 64 hex characters, which every stored password hash is encrypted
/// under.
pub(crate) fn read_pepper(path: &Path) -> Result<[u8; 32], &'static str> {
    let text = std::fs::read_to_string(path).map_err(|_| "cannot read HEALTH_AUTH_PEPPER_FILE")?;
    let text = text.trim();
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        })
        .collect::<Option<_>>()
        .ok_or("HEALTH_AUTH_PEPPER_FILE is not hex")?;
    bytes
        .try_into()
        .map_err(|_| "HEALTH_AUTH_PEPPER_FILE holds a 32-byte key, 64 hex characters")
}

/// The KMS master key (#268): 64 hex characters, read like the pepper key.
pub(crate) fn read_kms_key(path: &Path) -> Result<[u8; 32], &'static str> {
    let text = std::fs::read_to_string(path).map_err(|_| "cannot read HEALTH_KMS_KEY_FILE")?;
    let text = text.trim();
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        })
        .collect::<Option<_>>()
        .ok_or("HEALTH_KMS_KEY_FILE is not hex")?;
    bytes
        .try_into()
        .map_err(|_| "HEALTH_KMS_KEY_FILE holds a 32-byte key, 64 hex characters")
}

pub(crate) fn read_keys(path: &Path) -> Result<Vec<[u8; 32]>, &'static str> {
    let text = std::fs::read_to_string(path).map_err(|_| "cannot read HEALTH_AUTH_KEYS_FILE")?;
    let keys: Vec<[u8; 32]> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|line| {
            let bytes: Vec<u8> = (0..line.len())
                .step_by(2)
                .map(|i| {
                    line.get(i..i + 2)
                        .and_then(|h| u8::from_str_radix(h, 16).ok())
                })
                .collect::<Option<_>>()
                .ok_or("HEALTH_AUTH_KEYS_FILE holds a line that is not hex")?;
            bytes
                .try_into()
                .map_err(|_| "HEALTH_AUTH_KEYS_FILE keys are 32 bytes")
        })
        .collect::<Result<_, _>>()?;
    if keys.is_empty() {
        return Err("HEALTH_AUTH_KEYS_FILE holds no key");
    }
    Ok(keys)
}

/// The authorization server's routes over `connection`.
pub(crate) fn routes(
    connection: Connection,
    settings: &AuthSettings,
) -> Result<Router, &'static str> {
    let signer = TokenSigner::from_secrets(&settings.keys)
        .map_err(|_| "HEALTH_AUTH_KEYS_FILE holds an invalid key")?;
    let credentials =
        Credentials::new(settings.pepper.clone()).map_err(|_| "the pepper cannot be used")?;
    let policy = SessionPolicy::default();
    let fhir_store = SurrealStore::new(connection, Arc::new(SystemClock));
    let store = SurrealAuthStore::new(fhir_store.clone(), policy.hard_cap);
    let mut config = AuthConfig::new(settings.issuer.as_str(), "central", false);
    config.clients.clone_from(&settings.clients);
    config.login_page.clone_from(&settings.login_page);
    if let Some(portal) = &settings.portal {
        tracing::warn!("the patient portal sends one-time codes to a development outbox file");
        config.phone_sign_in = Some(PhoneSignIn::new(
            portal.country_code.as_str(),
            Arc::new(FileOutbox(portal.otp_outbox.clone())),
        ));
    }
    if !settings.snapshot_keys.is_empty() {
        let keys = settings
            .snapshot_keys
            .iter()
            .map(|k| SnapshotSigner::from_secret(k).map(|s| s.public()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?;
        config.snapshots = Some(SnapshotGate {
            facility: None,
            verifier: SnapshotVerifier::new(&keys)
                .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?,
            policy: SnapshotPolicy::default(),
        });
    }
    let accounts = store.clone();
    let studio_people = store.clone();
    // Edge provisioning and recovery-key escrow (#268): a one-time code, or the node's own
    // signature, is the only credential, so they are outside the gates.
    let mut provisioning = None;
    let mut sync = None;
    let mut nodes: Option<NodeRegistry> = None;
    // One hint hub for `/api/events`: the subjects' grants and the grants edges sync up (#224).
    let events = health_http::Events::default();
    if settings.issuing_ca.is_some() || settings.kms.is_some() {
        let registry = NodeRegistry::new(fhir_store.clone(), Arc::new(SystemClock), "central");
        // Sync with provisioned nodes (#81): each request is signed by the node (ADR 0062).
        sync = Some(sync_routes(
            fhir_store.clone(),
            registry.clone(),
            account_export(settings, &store, &credentials, &registry)?,
            settings.files.clone(),
            events.clone(),
            settings.definitions.as_ref(),
            settings.sync_concurrent,
        )?);
        alert_hourly(registry.clone());
        nodes = Some(registry.clone());
        let mut routes = Router::new();
        if let Some(issuer) = &settings.issuing_ca {
            let issuer: Arc<dyn Issuer> = issuer.clone();
            routes = routes.merge(health_provisioning::router(registry.clone(), issuer));
        }
        if let Some(kms) = &settings.kms {
            let kms: Arc<dyn KeyWrap> = kms.clone();
            routes = routes.merge(health_provisioning::recovery_router(registry, kms));
        }
        provisioning = Some(routes);
    }
    let server = AuthServer::new(config, signer, credentials, store, Arc::new(SystemClock));
    let mut api = server.session_route();
    if let Some(provisioning) = provisioning {
        api = api.merge(provisioning);
    }
    let mut router = Router::new().nest("/auth", server.router());
    if let (Some(policy), false) = (&settings.policy, settings.snapshot_keys.is_empty()) {
        let subjects = Subjects::new(server.verifier(), policy.roles.clone())
            .with_events(events.clone())
            .with_auditor(Auditor::new("central", sensitive(policy)));
        api = api.merge(
            subjects
                .routes()
                .layer(axum::middleware::from_fn(signed_in))
                .layer(axum::middleware::from_fn_with_state(
                    subjects.clone(),
                    subject_layer,
                )),
        );
        escalate_hourly(subjects.clone());
        // Caregiver delegation (#113): staff manage grants; patients see their dependents. The
        // policy's labels are the sensitive ones an adolescent's guardian does not see.
        let caregivers = CaregiverRoutes::new(
            fhir_store.clone(),
            accounts,
            Some(Arc::new(Auditor::new("central", sensitive(policy)))),
            Confidentiality {
                sensitive: policy
                    .labels
                    .iter()
                    .map(|l| (l.system.clone(), l.code.clone()))
                    .collect(),
                ..Confidentiality::default()
            },
            settings
                .portal
                .as_ref()
                .map_or("256", |p| p.country_code.as_str()),
        );
        api = api.nest(
            "/caregivers",
            caregivers
                .caregiver_router()
                .layer(axum::middleware::from_fn(signed_in))
                .layer(axum::middleware::from_fn_with_state(
                    subjects.clone(),
                    subject_layer,
                )),
        );
        // The Conflict Record review queue (#82), for staff with the conflict-resolution
        // permission.
        api = api.nest(
            "/sync/conflicts",
            health_sync_server::review_router(
                fhir_store.clone(),
                Auditor::new("central", sensitive(policy)),
            )
            .layer(axum::middleware::from_fn(signed_in))
            .layer(axum::middleware::from_fn_with_state(
                subjects.clone(),
                subject_layer,
            )),
        );
        // The Studio's authoring API (#492), at central only, over the package blob store.
        if let Some(blobs) = &settings.files {
            api = api.nest(
                "/studio",
                crate::studio::router(
                    publications(fhir_store.clone(), blobs.clone()),
                    studio_signer(),
                    studio_accounts(studio_people.clone()),
                )
                .layer(axum::middleware::from_fn(signed_in))
                .layer(axum::middleware::from_fn_with_state(
                    subjects.clone(),
                    subject_layer,
                )),
            );
            // The Facility settings page (#833; ADR 0067), at central only, beside the Studio.
            api = api.nest(
                "/facility-settings",
                crate::settings::router(
                    fhir_store.clone(),
                    publications(fhir_store.clone(), blobs.clone()),
                    studio_signer(),
                )
                .layer(axum::middleware::from_fn(signed_in))
                .layer(axum::middleware::from_fn_with_state(
                    subjects.clone(),
                    subject_layer,
                )),
            );
        }
        // The facility registry's places (#869): the session's area, and the NHFR import.
        api = api.nest(
            "/places",
            crate::places::router(
                fhir_store.clone(),
                settings
                    .files
                    .as_ref()
                    .map(|blobs| publications(fhir_store.clone(), blobs.clone())),
                Auditor::new("central", sensitive(policy)),
            )
            .layer(axum::middleware::from_fn(signed_in))
            .layer(axum::middleware::from_fn_with_state(
                subjects.clone(),
                subject_layer,
            )),
        );
        // Role assignment at a place (#873; ADR 0094), within the administrator's area.
        if let Some(key) = settings.snapshot_keys.first() {
            let signer = SnapshotSigner::from_secret(key)
                .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?;
            let keys = settings
                .snapshot_keys
                .iter()
                .map(|k| SnapshotSigner::from_secret(k).map(|s| s.public()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?;
            api = api.nest(
                "/assignments",
                crate::assignments::router(
                    studio_people.clone(),
                    fhir_store.clone(),
                    signer,
                    SnapshotVerifier::new(&keys)
                        .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?,
                    policy.roles.clone(),
                )
                .layer(axum::middleware::from_fn(signed_in))
                .layer(axum::middleware::from_fn_with_state(
                    subjects.clone(),
                    subject_layer,
                )),
            );
        }
        // The data explorer (#599): figures from the facilities' synced summaries, over the
        // session's area; and saved Visualizations and Dashboards (#602).
        api = api.nest(
            "/analytics",
            crate::analytics::router(
                fhir_store.clone(),
                crate::analytics::Catalogue::Published(
                    settings
                        .files
                        .as_ref()
                        .map(|blobs| publications(fhir_store.clone(), blobs.clone())),
                ),
                studio_accounts(studio_people.clone()),
                Arc::new(SystemClock),
            )
            .layer(axum::middleware::from_fn(signed_in))
            .layer(axum::middleware::from_fn_with_state(
                subjects.clone(),
                subject_layer,
            )),
        );
        let Routes {
            fhir,
            reviews,
            portal,
            stock,
            payments,
            momo,
            workflows,
            pricing,
            reception,
            consultation,
            programs,
            notes,
            pharmacy,
            laboratory,
            inbox,
            care_plans,
            requests,
        } = fhir(fhir_store, settings, policy, subjects);
        api = api.nest("/pricing", pricing);
        api = api.nest("/reception", reception);
        api = api.nest("/consultation", consultation);
        api = api.nest("/programs", programs);
        api = api.nest("/notes", notes);
        api = api.nest("/pharmacy", pharmacy);
        api = api.nest("/laboratory", laboratory);
        api = api.nest("/inbox", inbox);
        api = api.nest("/care-plans", care_plans);
        api = api.nest("/requests", requests);
        // Edges whose facility has an MTN account collect through central's relay (#124),
        // signed as their sync requests are.
        if let (Some(registry), Some(momo)) = (&nodes, &momo) {
            router = router.merge(momo.relay_routes(Arc::new(registry.clone())));
        }
        if let Some(payments) = payments {
            api = api.nest("/payments", payments);
        }
        if let Some(workflows) = workflows {
            api = api.nest("/workflow", workflows);
        }
        router = router.nest("/fhir", fhir);
        // Stock (#130): receiving, stock on hand, reorder and requisitions, for staff.
        api = api.nest("/stock", stock);
        if let Some(reviews) = reviews {
            api = api.nest("/registry/reviews", reviews);
        }
        // The portal's self-registration (#111), for patients signed in by phone.
        if let (Some(portal), Some(_)) = (portal, &settings.portal) {
            api = api.nest(
                "/portal",
                portal
                    .merge(caregivers.dependents_router())
                    .layer(axum::middleware::from_fn(signed_in))
                    .layer(axum::middleware::from_fn_with_state(
                        server.verifier(),
                        patient_layer::<SurrealAuthStore>,
                    )),
            );
        }
    }
    if let Some(sync) = sync {
        router = router.merge(sync);
    }
    Ok(router.nest("/api", api))
}

/// Central's publication lifecycle over `store` and the package blob store, as the `package`
/// commands run it.
fn publications(
    store: SurrealStore,
    blobs: health_files::FsBlobStore,
) -> health_publication::Publications {
    health_publication::Publications::new(
        store,
        blobs,
        Arc::new(SystemClock),
        health_packages::Schemas::platform(),
        Arc::new(health_publication::WorkflowSandbox),
        "central",
    )
    .with_actions(crate::studio::actions::catalogue())
}

/// The account id of each username, for the Studio's handover and reassignment (#493) and for
/// sharing a Dashboard with a person (#602).
fn studio_accounts(store: SurrealAuthStore) -> crate::studio::Accounts {
    Arc::new(move |username: String| {
        let store = store.clone();
        Box::pin(async move {
            health_auth::AuthStore::account_by_username(&store, &username)
                .await
                .map(|account| account.map(|account| account.id.to_string()))
                .map_err(|error| error.to_string())
        })
    })
}

/// The publication-signing key the Studio publishes with, when central is given one
/// (`HEALTH_PUBLICATION_KEY_FILE`); without it, publishing from the Studio answers 503.
fn studio_signer() -> Option<Arc<health_publication::LocalSigner>> {
    std::env::var_os("HEALTH_PUBLICATION_KEY_FILE")?;
    match crate::package::signer() {
        Ok(signer) => Some(Arc::new(signer)),
        Err(_) => {
            tracing::error!(error.kind = "publication-key", "the Studio cannot publish");
            None
        }
    }
}

/// Re-derives each completed response a group carries (ADR 0022; questionnaire-extraction.md
/// § Re-derivation at authority): a mapping central does not hold rejects the group
/// `metadata_incompatible`, and resources that are not what central derives reject it
/// `extraction_mismatch`.
struct Rederive(FhirServer);

impl health_sync_server::GroupCheck for Rederive {
    fn check<'a>(
        &'a self,
        group: &'a health_sync_protocol::Group,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<health_sync_protocol::Outcome>> + Send + 'a>,
    > {
        use health_sync_protocol::{Kind, Outcome, Reason};
        Box::pin(async move {
            let versions = || {
                group
                    .items
                    .iter()
                    .filter(|i| i.kind == Kind::Version && !i.deleted)
            };
            let arrived: std::collections::BTreeMap<String, serde_json::Value> = versions()
                .map(|i| {
                    (
                        format!("{}/{}", i.resource_type, i.resource_id),
                        i.body.clone(),
                    )
                })
                .collect();
            for response in versions().filter(|i| i.resource_type == "QuestionnaireResponse") {
                let refused = |reason, detail: String| Some(Outcome::Rejected { reason, detail });
                match self.0.rederive(&response.body, &arrived).await {
                    Ok(()) => {}
                    Err(health_fhir_server::Rederivation::UnknownMapping(mapping)) => {
                        return refused(
                            Reason::MetadataIncompatible,
                            format!("the Extraction Mapping {mapping} is not held here"),
                        );
                    }
                    Err(health_fhir_server::Rederivation::Mismatch(detail)) => {
                        return refused(Reason::ExtractionMismatch, detail);
                    }
                    Err(health_fhir_server::Rederivation::Failed(detail)) => {
                        return refused(
                            Reason::Invalid,
                            format!("the extraction does not run here: {detail}"),
                        );
                    }
                }
            }
            None
        })
    }
}

/// Each edge's staff and their snapshots, sent with every sync round (#889), when central signs
/// snapshots under an access policy; otherwise `None`, and edges get them only in a
/// provisioning bundle.
fn account_export(
    settings: &AuthSettings,
    store: &SurrealAuthStore,
    credentials: &Credentials,
    registry: &NodeRegistry,
) -> Result<Option<health_sync_server::AccountExport>, &'static str> {
    let (Some(key), Some(policy)) = (settings.snapshot_keys.first(), &settings.policy) else {
        return Ok(None);
    };
    let signer = SnapshotSigner::from_secret(key)
        .map_err(|_| "HEALTH_AUTH_SNAPSHOT_KEYS_FILE holds an invalid key")?;
    Ok(Some(health_sync_server::AccountExport::new(
        store.clone(),
        credentials.clone(),
        signer,
        local_config(policy),
        registry.clone(),
    )))
}

/// The `/sync/v1` endpoints (#81; ADR 0062). Peers on this release or the one before are served;
/// no package is approved yet, so a peer reporting one is quarantined.
fn sync_routes(
    store: SurrealStore,
    registry: NodeRegistry,
    accounts: Option<health_sync_server::AccountExport>,
    files: Option<health_files::FsBlobStore>,
    events: health_http::Events,
    definitions: Option<&crate::activation::Definitions>,
    concurrent: usize,
) -> Result<Router, &'static str> {
    // Completed responses are re-derived here, the authority, before their group applies (ADR
    // 0022), with the mappings central holds and searches as the FHIR server does.
    let searched = match definitions {
        Some(definitions) => store.clone().with_shared_registry(&definitions.search),
        None => store.clone().with_registry(search_registry()),
    };
    let rederive = Arc::new(Rederive(FhirServer::new(
        searched,
        "urn:health:central",
        Arc::new(Unrestricted),
    )));
    let compatibility = health_sync_protocol::Compatibility {
        protocol: health_sync_protocol::PROTOCOL,
        software: env!("CARGO_PKG_VERSION")
            .parse()
            .map_err(|_| "the package version is not major.minor.patch")?,
        approved: std::collections::BTreeSet::new(),
    };
    conflicts_hourly(store.clone());
    let server = health_sync_server::SyncServer::new(store, registry, compatibility)
        .with_events(events)
        .with_check(rederive)
        .with_concurrent_resyncs(concurrent);
    let server = match accounts {
        Some(accounts) => server.with_accounts(accounts),
        None => server,
    };
    Ok(match files {
        Some(files) => server.with_blobs(files),
        None => server,
    }
    .router())
}

/// MoMo collections for the facilities in `accounts` (#124), polling every minute; `None`,
/// logged, when they cannot run.
fn momo_service(
    store: &SurrealStore,
    payments: &health_fhir_server::PaymentConfig,
    accounts: &health_integration::mobile_money::MomoAccounts,
) -> Option<
    Arc<
        health_integration::mobile_money::MomoService<
            health_integration::mobile_money::HttpsTransport,
        >,
    >,
> {
    use health_integration::mobile_money::{HttpsTransport, MomoService};

    let built = HttpsTransport::new(&accounts.base_url).and_then(|transport| {
        MomoService::new(
            store.clone(),
            accounts,
            transport,
            |facility| payments.settings_for(facility),
            Arc::new(SystemClock),
        )
    });
    match built {
        Ok(service) => {
            let service = Arc::new(service);
            service.spawn_poller();
            tracing::info!(
                facilities = accounts.facilities.len(),
                "MTN MoMo collections are on"
            );
            Some(service)
        }
        Err(error) => {
            tracing::error!(alert = "momo-off", %error, "MTN MoMo collections are off");
            None
        }
    }
}

/// Fires the timers due on central's own workflow instances every 30 seconds (#98; #100), with
/// the definitions activation runs; a failed round is logged and the next one tries again.
fn workflow_upkeep(workflows: health_fhir_server::WorkflowConfig, store: SurrealStore) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            every.tick().await;
            match workflows.upkeep(&store).await {
                Ok(done) if done.fired > 0 => {
                    tracing::info!(fired = done.fired, "workflow timers fired")
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "workflow upkeep failed; it runs again"),
            }
        }
    });
}

/// Hourly sync upkeep: raises `sync-conflicts-ageing` while any Conflict Record has been open for
/// more than 7 days (#82), and prunes the change log and receipts older than the 180-day horizon,
/// after which a node that was offline longer re-seeds (#83; synchronization.md § Tombstones,
/// retention and long outages).
fn conflicts_hourly(store: SurrealStore) {
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            hourly.tick().await;
            let horizon =
                health_time::Timestamp::now() - health_time::SignedDuration::from_hours(24 * 180);
            if let Err(error) = store.prune_log(horizon).await {
                tracing::warn!(%error, "cannot prune the sync change log");
            }
            // Inter-facility transfers (#247): dispatched and not received in 14 days, and
            // receipts with no dispatch.
            match store.stale_transfers(14).await {
                Ok((unreceived, undispatched)) => {
                    if !unreceived.is_empty() {
                        tracing::warn!(alert = "transfer-unreceived", transfers = ?unreceived, "transfers dispatched over 14 days ago are not received");
                    }
                    if !undispatched.is_empty() {
                        tracing::warn!(alert = "transfer-undispatched", transfers = ?undispatched, "transfers were received with no dispatch");
                    }
                }
                Err(error) => tracing::warn!(%error, "cannot check transfers"),
            }
            let week_ago =
                health_time::Timestamp::now() - health_time::SignedDuration::from_hours(24 * 7);
            match store.open_conflicts(Some(week_ago)).await {
                Ok(aged) if !aged.is_empty() => tracing::warn!(
                    alert = "sync-conflicts-ageing",
                    count = aged.len(),
                    oldest = %aged[0].opened_at,
                    "Conflict Records have been open for more than 7 days"
                ),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "cannot read the Conflict Record queue"),
            }
        }
    });
}

/// Keeps the standing alerts of ADR 0048 going, hourly: every active edge running under an
/// encryption exemption, and every recovery key read out and not yet rotated.
fn alert_hourly(registry: NodeRegistry) {
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            hourly.tick().await;
            match registry.exempt().await {
                Ok(nodes) => {
                    for node in nodes {
                        tracing::warn!(alert = "encryption-exempt", node = %node.id, facility = %node.facility, "an edge runs without full-disk encryption, under an exemption");
                    }
                }
                Err(error) => tracing::error!(%error, "the node registry could not be read"),
            }
            match registry.used_recovery_keys().await {
                Ok(keys) => {
                    for key in keys {
                        tracing::warn!(alert = "recovery-key-used", node = %key.node, volume = key.volume.as_str(), "a disk recovery key was read out and the edge has not rotated it");
                    }
                }
                Err(error) => tracing::error!(%error, "the recovery keys could not be read"),
            }
        }
    });
}

/// The FHIR API: every interaction decided for the request's subject at central's scope, and
/// audited (ADR 0056).
/// The client registry's configuration and the platform's default Matching Rules (until the
/// configuration package supplies them), when `HEALTH_REGISTRY_NIN_SYSTEM` is set.
fn registry_rules(
    settings: &AuthSettings,
) -> Option<(
    health_registries_app::fhir::RegistryConfig,
    health_client_registry::matching::MatchingRules,
)> {
    let nin = settings.registry_nin_system.as_deref()?;
    Some((
        health_registries_app::fhir::RegistryConfig {
            nin_system: nin.to_owned(),
        },
        health_client_registry::matching::MatchingRules::platform_default(
            nin,
            &[nin, health_registries_app::fhir::ECID_SYSTEM],
        ),
    ))
}

/// Escalates overdue break-glass reviews every hour (offline-auth.md § Break-glass).
fn escalate_hourly(subjects: Subjects<SurrealAuthStore>) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            every.tick().await;
            match subjects.escalate_overdue().await {
                Ok(0) => {}
                Ok(escalated) => tracing::warn!(
                    escalated,
                    outcome = "break-glass-reviews-overdue",
                    "break-glass reviews are overdue"
                ),
                Err(_) => tracing::warn!(
                    error.kind = "escalation-failed",
                    "break-glass reviews not checked"
                ),
            }
        }
    });
}

/// Recomputes block counts every hour (ADR 0055), starting now.
fn recount_hourly(store: SurrealStore) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            every.tick().await;
            match store.recount_blocks().await {
                Ok(blocks) => tracing::info!(
                    blocks,
                    outcome = "blocks-recounted",
                    "block counts recomputed"
                ),
                Err(_) => {
                    tracing::warn!(error.kind = "recount-failed", "block counts not recomputed")
                }
            }
        }
    });
}

/// The search parameters a node supports, shared with the edge (#106).
pub(crate) use health_fhir_server::{registry_with, search_registry};

/// The policy's sensitive labels, as the auditor takes them.
fn sensitive(policy: &AccessPolicy) -> Vec<(String, String)> {
    policy
        .labels
        .iter()
        .map(|l| (l.system.clone(), l.code.clone()))
        .collect()
}

/// The routes built over the FHIR server, each behind its own layer.
struct Routes {
    /// `/fhir`.
    fhir: Router,
    /// The registry review queue, with the registry.
    reviews: Option<Router>,
    /// The portal, with the registry.
    portal: Option<Router>,
    /// Stock.
    stock: Router,
    /// Payments, with tills.
    payments: Option<Router>,
    /// MTN MoMo collections, with the facilities' accounts (#124).
    momo: Option<
        Arc<
            health_integration::mobile_money::MomoService<
                health_integration::mobile_money::HttpsTransport,
            >,
        >,
    >,
    /// Workflows, with development definitions.
    workflows: Option<Router>,
    /// Price Books and rules.
    pricing: Router,
    /// Reception and queues.
    reception: Router,
    consultation: Router,
    programs: Router,
    notes: Router,
    pharmacy: Router,
    laboratory: Router,
    inbox: Router,
    care_plans: Router,
    requests: Router,
}

fn fhir(
    store: SurrealStore,
    settings: &AuthSettings,
    policy: &AccessPolicy,
    subjects: Subjects<SurrealAuthStore>,
) -> Routes {
    // Facility-scope records are searched by their facility tag (ADR 0057). With activation,
    // the registry is shared with it, which adds the active packages' parameters (#89).
    let store = match &settings.definitions {
        Some(definitions) => store.with_shared_registry(&definitions.search),
        None => store.with_registry(search_registry()),
    };
    // With the registry, source Patients carry their blocking keys, and block counts are kept.
    let store = match registry_rules(settings) {
        Some((config, rules)) => {
            let store = store.with_blocking(Arc::new(
                health_registries_app::matching::RegistryBlocking::new(rules, config),
            ));
            recount_hourly(store.clone());
            store
        }
        None => store,
    };
    let rules: Vec<LabelRule> = policy
        .labels
        .iter()
        .map(|l| LabelRule {
            label: Label::new(&l.system, &l.code),
            program: l.program.clone(),
        })
        .collect();
    let origin = settings
        .issuer
        .split('/')
        .take(3)
        .collect::<Vec<_>>()
        .join("/");
    let mut fhir = FhirServer::new(store, format!("{origin}/fhir"), Arc::new(Unrestricted))
        .with_access_control(
            Pdp::new(rules).with_scope(NodeScope::Central),
            Arc::new(FacilityTag),
        )
        .with_audit(Auditor::new("central", sensitive(policy)))
        // Submitted QuestionnaireResponses are re-validated against their Questionnaire (#92).
        .with_questionnaire_checks()
        .with_extraction();
    // Attachments whose blob has not arrived read as pending (ADR 0021).
    if let Some(files) = &settings.files {
        fhir = fhir.with_attachments(files.clone());
    }
    if let Some(rules) = registry_rules(settings) {
        fhir = fhir
            .with_client_registry(rules.0, rules.1)
            .with_registration(health_registries_app::register::MrnSettings {
                node: settings.node_code.clone(),
                format: health_identifiers::NumberFormat {
                    padding: 6,
                    ..health_identifiers::NumberFormat::default()
                },
                system: "urn:health:mrn".into(),
            });
    }
    let layer = axum::middleware::from_fn_with_state(subjects, subject_layer);
    // Inside the subject layer: a request without credentials is refused before it is read.
    let signed = || axum::middleware::from_fn(signed_in);
    // The registry review queue (#203), with the registry.
    let reviews = registry_rules(settings).map(|_| {
        fhir.registry_review_router()
            .layer(signed())
            .layer(layer.clone())
    });
    // The portal, with the registry; its patients pass `patient_layer`, not the subject layer.
    // The patient's requests (#114) are the portal's too.
    let portal = registry_rules(settings)
        .map(|_| fhir.portal_router().merge(fhir.patient_requests_router()));
    if let Some(payments) = settings.payments.clone() {
        fhir = fhir.with_payments(payments);
    }
    if let Some(definitions) = &settings.definitions {
        fhir = fhir
            .with_profiles(definitions.profiles.clone())
            .with_terminology(definitions.terminology.clone());
    }
    if let Some(workflows) = settings.workflows.clone() {
        // Central decides its own instances: their timers fire here (#98; #100).
        workflow_upkeep(workflows.clone(), fhir.store().clone());
        fhir = fhir.with_workflows(workflows);
    }
    // Workflows, tasks and worklists (#99), from the development definitions.
    let workflows = settings
        .workflows
        .as_ref()
        .map(|_| fhir.workflow_router().layer(signed()).layer(layer.clone()));
    // Price Books and rules (#120): edited and approved at central only.
    fhir = fhir.with_pricing(settings.pricing.clone());
    let pricing = fhir.pricing_router().layer(signed()).layer(layer.clone());
    // Check-in, Encounters and patient-flow queues (#102), for the session's facility.
    let reception = fhir.reception_router().layer(signed()).layer(layer.clone());
    let consultation = fhir
        .consultation_router()
        .layer(signed())
        .layer(layer.clone());
    let programs = fhir.programs_router().layer(signed()).layer(layer.clone());
    let notes = fhir.notes_router().layer(signed()).layer(layer.clone());
    let pharmacy = fhir.pharmacy_router().layer(signed()).layer(layer.clone());
    let laboratory = fhir
        .laboratory_router()
        .layer(signed())
        .layer(layer.clone());
    let inbox = fhir.inbox_router().layer(signed()).layer(layer.clone());
    let care_plans = fhir
        .care_plans_router()
        .layer(signed())
        .layer(layer.clone());
    let requests = fhir.requests_router().layer(signed()).layer(layer.clone());
    let stock = fhir.inventory_router().layer(signed()).layer(layer.clone());
    // Payments and cashier shifts (#254), for the session's facility; with the facilities' MTN
    // accounts, MoMo collections (#124), whose public callback route is outside the sign-in.
    let momo = match (&settings.payments, &settings.momo) {
        (Some(payments), Some(accounts)) => momo_service(fhir.store(), payments, accounts),
        _ => None,
    };
    let payments = settings.payments.as_ref().map(|_| {
        let authed = match &momo {
            Some(service) => fhir.payments_router().merge(service.routes()),
            None => fhir.payments_router(),
        };
        let routes = authed.layer(signed()).layer(layer.clone());
        match &momo {
            Some(service) => routes.merge(service.callback_route()),
            None => routes,
        }
    });
    Routes {
        fhir: fhir.router().layer(layer),
        reviews,
        portal,
        stock,
        payments,
        momo,
        workflows,
        pricing,
        reception,
        consultation,
        programs,
        notes,
        pharmacy,
        laboratory,
        inbox,
        care_plans,
        requests,
    }
}

/// `/auth`, `/api/session` and `/fhir`, forwarded (paths intact) to the routes once they are
/// built, and 503 until then.
pub(crate) fn gate(ready: Arc<OnceCell<Router>>) -> Router {
    let service = tower::service_fn(move |request: Request<Body>| {
        let ready = Arc::clone(&ready);
        async move {
            let response = match ready.get() {
                Some(router) => {
                    // A fresh request: the gate's own route parameters must not reach the
                    // routes' extractors.
                    let (parts, body) = request.into_parts();
                    let mut fresh = Request::new(body);
                    *fresh.method_mut() = parts.method;
                    *fresh.uri_mut() = parts.uri;
                    *fresh.version_mut() = parts.version;
                    *fresh.headers_mut() = parts.headers;
                    router.clone().oneshot(fresh).await.into_response()
                }
                None => (StatusCode::SERVICE_UNAVAILABLE, "sign-in is starting").into_response(),
            };
            Ok::<Response, Infallible>(response)
        }
    });
    Router::new()
        .route_service("/auth/{*rest}", service.clone())
        .route_service("/api/session", service.clone())
        .route_service("/api/break-glass", service.clone())
        .route_service("/api/events", service.clone())
        .route_service("/api/registry/reviews", service.clone())
        .route_service("/api/registry/reviews/{*rest}", service.clone())
        .route_service("/api/portal/{*rest}", service.clone())
        .route_service("/api/stock/{*rest}", service.clone())
        .route_service("/api/payments/{*rest}", service.clone())
        .route_service("/api/workflow/{*rest}", service.clone())
        .route_service("/api/pricing/{*rest}", service.clone())
        .route_service("/api/reception/{*rest}", service.clone())
        .route_service("/api/consultation/{*rest}", service.clone())
        .route_service("/api/programs/{*rest}", service.clone())
        .route_service("/api/notes/{*rest}", service.clone())
        .route_service("/api/pharmacy/{*rest}", service.clone())
        .route_service("/api/laboratory/{*rest}", service.clone())
        .route_service("/api/studio/{*rest}", service.clone())
        .route_service("/api/facility-settings", service.clone())
        .route_service("/api/facility-settings/{*rest}", service.clone())
        .route_service("/api/places/{*rest}", service.clone())
        .route_service("/api/assignments/{*rest}", service.clone())
        .route_service("/api/analytics/{*rest}", service.clone())
        .route_service("/api/inbox", service.clone())
        .route_service("/api/inbox/{*rest}", service.clone())
        .route_service("/api/care-plans/{*rest}", service.clone())
        .route_service("/api/requests/{*rest}", service.clone())
        .route_service("/api/sync/conflicts", service.clone())
        .route_service("/api/sync/conflicts/{*rest}", service.clone())
        .route_service("/api/caregivers", service.clone())
        .route_service("/api/caregivers/{*rest}", service.clone())
        .route_service("/api/break-glass/{*rest}", service.clone())
        // Edge provisioning, recovery-key escrow and sync (#140: the route matrix found them
        // unreachable through the gate).
        .route_service("/api/provisioning/{*rest}", service.clone())
        .route_service("/sync/{*rest}", service.clone())
        .route_service("/fhir", service.clone())
        .route_service("/fhir/{*rest}", service)
}

#[cfg(test)]
mod route_matrix;

#[cfg(test)]
mod tests {
    use health_surrealdb::{MIGRATIONS, Settings, Target, migrate};
    use http_body_util::BodyExt;

    use super::*;

    pub(super) fn settings() -> AuthSettings {
        AuthSettings {
            issuer: "https://central.test/auth".into(),
            keys: vec![[9u8; 32], [8u8; 32]],
            pepper: Vec::new(),
            clients: vec![Client {
                id: "health-client".into(),
                redirect_uris: vec!["https://central.test/callback".into()],
                patient: false,
            }],
            login_page: Some("/sign-in".into()),
            snapshot_keys: Vec::new(),
            policy: None,
            registry_nin_system: None,
            portal: None,
            payments: None,
            momo: None,
            issuing_ca: None,
            kms: None,
            files: None,
            workflows: None,
            definitions: None,
            sync_concurrent: health_sync_server::DEFAULT_CONCURRENT,
            pricing: health_fhir_server::PricingConfig {
                currency: "UGX".into(),
            },
            node_code: "C1".parse().expect("node code"),
        }
    }

    #[tokio::test]
    async fn the_gate_answers_503_until_the_database_is_ready() {
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let discovery = || {
            Request::get("/auth/.well-known/openid-configuration")
                .body(Body::empty())
                .expect("request")
        };
        assert_eq!(
            app.clone()
                .oneshot(discovery())
                .await
                .expect("response")
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let connection = Connection::open(&Settings {
            target: Target::Memory,
            namespace: "central".into(),
            database: "main".into(),
        })
        .await
        .expect("open");
        migrate(&connection, MIGRATIONS).await.expect("migrate");
        let _ = ready.set(routes(connection, &settings()).expect("routes"));
        let response = app.clone().oneshot(discovery()).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let metadata: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            metadata["token_endpoint"],
            "https://central.test/auth/token"
        );
        // Both keys are published: tokens signed before a rotation stay verifiable.
        let jwks = app
            .clone()
            .oneshot(
                Request::get("/auth/jwks")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let keys: serde_json::Value =
            serde_json::from_slice(&jwks.into_body().collect().await.expect("body").to_bytes())
                .expect("json");
        assert_eq!(keys["keys"].as_array().map(Vec::len), Some(2));
        // The authorized route answers 401 without a token, and /authorize sends the browser to
        // the web client's sign-in page.
        let session = app
            .clone()
            .oneshot(
                Request::get("/api/session")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(session.status(), StatusCode::UNAUTHORIZED);
        let authorize = app
            .oneshot(Request::get("/auth/authorize?response_type=code&client_id=health-client&redirect_uri=https%3A%2F%2Fcentral.test%2Fcallback&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256").body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(authorize.status(), StatusCode::SEE_OTHER);
        assert!(
            authorize.headers()["location"]
                .to_str()
                .expect("location")
                .starts_with("/sign-in?")
        );
    }

    #[tokio::test]
    async fn the_portal_signs_patients_in_by_phone_and_registers_them() {
        let connection = Connection::open(&Settings {
            target: Target::Memory,
            namespace: "central".into(),
            database: "main".into(),
        })
        .await
        .expect("open");
        migrate(&connection, MIGRATIONS).await.expect("migrate");
        let dir = tempfile::tempdir().expect("dir");
        let outbox = dir.path().join("otp");
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![[7u8; 32]];
        settings.registry_nin_system = Some("urn:health:nin".into());
        settings.policy = Some(AccessPolicy::default());
        settings.clients.push(Client {
            id: "health-portal".into(),
            redirect_uris: vec!["https://central.test/portal/callback".into()],
            patient: true,
        });
        settings.portal = Some(PortalSettings {
            country_code: "256".into(),
            otp_outbox: outbox.clone(),
        });
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));

        let request = [
            ("response_type", "code"),
            ("client_id", "health-portal"),
            ("redirect_uri", "https://central.test/portal/callback"),
            ("scope", "openid"),
            ("state", "s"),
            (
                "code_challenge",
                "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
            ),
            ("code_challenge_method", "S256"),
        ];
        let with = |extra: &[(&'static str, String)]| {
            let mut fields: Vec<(&str, String)> =
                request.iter().map(|(k, v)| (*k, (*v).to_owned())).collect();
            fields.extend(extra.iter().cloned());
            fields
        };
        let post = |path: &str, fields: Vec<(&str, String)>| {
            let pairs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            form(path, &pairs)
        };
        let (status, _, _) = send(
            &app,
            post("/auth/otp", with(&[("phone", "0772 123456".into())])),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let line = std::fs::read_to_string(&outbox).expect("outbox");
        let code = line
            .strip_prefix("+256772123456 ")
            .expect("the code went to the outbox")
            .trim()
            .to_owned();
        let (_, _, location) = send(
            &app,
            post(
                "/auth/authorize",
                with(&[("phone", "0772123456".into()), ("code", code)]),
            ),
        )
        .await;
        let location = location.expect("redirect");
        let code = form_urlencoded::parse(location.split_once('?').expect("query").1.as_bytes())
            .find(|(k, _)| k == "code")
            .expect("code")
            .1
            .into_owned();
        let (status, body, _) = send(
            &app,
            form(
                "/auth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", "https://central.test/portal/callback"),
                    ("client_id", "health-portal"),
                    (
                        "code_verifier",
                        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                    ),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tokens: serde_json::Value = serde_json::from_str(&body).expect("json");
        let bearer = format!("Bearer {}", tokens["access_token"].as_str().expect("token"));
        let portal = |method: &str, body: Option<serde_json::Value>, auth: bool| {
            let mut request = Request::builder()
                .method(method)
                .uri("/api/portal/registration");
            if auth {
                request = request.header("authorization", bearer.as_str());
            }
            if body.is_some() {
                request = request.header("content-type", "application/json");
            }
            request
                .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
                .expect("request")
        };
        assert_eq!(
            send(&app, portal("GET", None, false)).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&app, portal("GET", None, true)).await.0,
            StatusCode::NOT_FOUND
        );
        let text = |link: &str, value: &str| serde_json::json!({ "linkId": link, "answer": [{ "valueString": value }] });
        let response = serde_json::json!({
            "resourceType": "QuestionnaireResponse",
            "questionnaire": "urn:health:questionnaire/self-registration",
            "status": "completed",
            "item": [
                text("given", "Grace"),
                text("family", "Nakato"),
                { "linkId": "birthDate", "answer": [{ "valueDate": "1990-04-12" }] },
                { "linkId": "gender", "answer": [{ "valueCoding": { "code": "female" } }] },
            ],
        });
        let (status, body, _) = send(&app, portal("POST", Some(response), true)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let registered: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(registered["status"], "completed");
        assert_eq!(registered["access"], "self-submitted");
    }

    pub(super) async fn send(
        app: &Router,
        request: Request<Body>,
    ) -> (StatusCode, String, Option<String>) {
        let response = app.clone().oneshot(request).await.expect("response");
        let location = response
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (
            status,
            String::from_utf8_lossy(&body).into_owned(),
            location,
        )
    }

    pub(super) fn form(path: &str, fields: &[(&str, &str)]) -> Request<Body> {
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        Request::post(path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .expect("request")
    }

    #[tokio::test]
    async fn fhir_is_served_to_signed_in_users_with_their_roles_permissions() {
        use health_auth::SnapshotSigner;
        use health_identity::snapshot::{PermissionSnapshot, RoleAssignment};
        use health_identity::{AccountId, AccountStatus, Lockout, LoginAccount};

        let connection = Connection::open(&Settings {
            target: Target::Memory,
            namespace: "central".into(),
            database: "main".into(),
        })
        .await
        .expect("open");
        migrate(&connection, MIGRATIONS).await.expect("migrate");
        let snapshot_key = [7u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": { "clinician": ["Patient.crs"], "cashier": ["Invoice.crus"] },
            "labels": [{ "system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV", "program": "hiv" }],
        }))
        .expect("policy");
        // Provision a clinician at KAM013, as central's workforce registry will.
        let provisioning = SurrealAuthStore::new(
            SurrealStore::new(connection.clone(), Arc::new(SystemClock)),
            SessionPolicy::default().hard_cap,
        );
        let credentials = Credentials::new(Vec::new()).expect("credentials");
        let account = AccountId(uuid::Uuid::now_v7());
        provisioning
            .put_account(&LoginAccount {
                id: account,
                username: "nakato".into(),
                credential: credentials
                    .credential(account, "correct horse battery")
                    .expect("hash"),
                status: AccountStatus::Active,
                lockout: Lockout::default(),
            })
            .await
            .expect("account");
        let issued = health_time::Timestamp::now();
        let snapshot = PermissionSnapshot {
            account,
            facility: "KAM013".into(),
            roles: vec![RoleAssignment {
                role: "clinician".into(),
                locations: vec![],
            }],
            programs: vec![],
            issued_at: issued,
            not_after: SnapshotPolicy::default().not_after(issued),
            snapshot_version: 1,
        };
        let jws = SnapshotSigner::from_secret(&snapshot_key)
            .expect("key")
            .sign(&snapshot, &policy.roles)
            .expect("sign");
        provisioning
            .put_snapshot(account, "KAM013", &jws)
            .await
            .expect("snapshot");

        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![snapshot_key];
        settings.registry_nin_system = Some("urn:health:nin".into());
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));

        // Sign in: one facility, so none need be named.
        let (_, _, location) = send(
            &app,
            form(
                "/auth/authorize",
                &[
                    ("response_type", "code"),
                    ("client_id", "health-client"),
                    ("redirect_uri", "https://central.test/callback"),
                    ("scope", "openid"),
                    ("state", "s"),
                    (
                        "code_challenge",
                        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                    ),
                    ("code_challenge_method", "S256"),
                    ("username", "nakato"),
                    ("password", "correct horse battery"),
                ],
            ),
        )
        .await;
        let location = location.expect("redirect");
        let code = form_urlencoded::parse(location.split_once('?').expect("query").1.as_bytes())
            .find(|(k, _)| k == "code")
            .expect("code")
            .1
            .into_owned();
        let (status, body, _) = send(
            &app,
            form(
                "/auth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", "https://central.test/callback"),
                    ("client_id", "health-client"),
                    (
                        "code_verifier",
                        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                    ),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tokens: serde_json::Value = serde_json::from_str(&body).expect("json");
        let bearer = format!("Bearer {}", tokens["access_token"].as_str().expect("token"));
        let fhir = |method: &str,
                    path: &str,
                    body: Option<serde_json::Value>,
                    purpose: Option<&str>,
                    auth: bool| {
            let mut request = Request::builder().method(method).uri(path);
            if auth {
                request = request.header("authorization", bearer.as_str());
            }
            if let Some(purpose) = purpose {
                request = request.header("x-purpose-of-use", purpose);
            }
            if body.is_some() {
                request = request.header("content-type", "application/fhir+json");
            }
            request
                .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
                .expect("request")
        };

        // No route serves FHIR data without a signed-in user; the CapabilityStatement is open.
        assert_eq!(
            send(
                &app,
                fhir(
                    "GET",
                    "/fhir/Patient/018f0000-0000-7000-8000-000000000000",
                    None,
                    None,
                    false
                )
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&app, fhir("GET", "/fhir/metadata", None, None, false))
                .await
                .0,
            StatusCode::OK
        );
        // The clinician's role creates and reads Patients.
        let (status, body, _) = send(
            &app,
            fhir(
                "POST",
                "/fhir/Patient",
                Some(serde_json::json!({ "resourceType": "Patient" })),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).expect("json")["id"]
            .as_str()
            .expect("id")
            .to_owned();
        let (status, _, _) = send(
            &app,
            fhir(
                "GET",
                &format!("/fhir/Patient/{id}"),
                None,
                Some("TREAT"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // But not Invoices, which another role holds.
        let (status, _, _) = send(
            &app,
            fhir(
                "POST",
                "/fhir/Invoice",
                Some(serde_json::json!({ "resourceType": "Invoice", "status": "draft" })),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Patient/$match ranks candidates for anyone who may search Patients.
        let (status, body, _) = send(
            &app,
            fhir(
                "POST",
                "/fhir/Patient/$match",
                Some(serde_json::json!({ "resourceType": "Parameters", "parameter": [
                    { "name": "resource", "resource": { "resourceType": "Patient", "name": [{ "family": "Nakato", "given": ["Grace"] }], "birthDate": "1990-04-02", "gender": "female" } },
                ] })),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Reception registers a new patient, with this node's MRN.
        let (status, body, _) = send(
            &app,
            fhir(
                "POST",
                "/fhir/Patient/$register",
                Some(serde_json::json!({ "resourceType": "Parameters", "parameter": [
                    { "name": "resource", "resource": { "resourceType": "Patient", "name": [{ "family": "Achen", "given": ["Ruth"] }], "birthDate": "1985-01-20", "gender": "female" } },
                    { "name": "confirmedNew", "valueBoolean": true },
                ] })),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("KAM013-C1-000001"), "{body}");
        // The registry review queue is served, to reviewers only.
        let (status, body, _) =
            send(&app, fhir("GET", "/api/registry/reviews", None, None, true)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // The registry's operations are served, to reviewers only.
        let (status, body, _) = send(
            &app,
            fhir(
                "POST",
                &format!("/fhir/Patient/{id}/$link"),
                None,
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // An unknown purpose of use is refused.
        let (status, body, _) = send(
            &app,
            fhir(
                "GET",
                &format!("/fhir/Patient/{id}"),
                None,
                Some("SNOOPING"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    /// Central's database, with the sample places imported (the district test's NHFR file):
    /// region-central, district-kampala (KAM013, KAM020, each with the NHFR's DHIS2 org unit ID)
    /// and district-wakiso (WAK001, with none).
    async fn sample_places() -> Connection {
        use health_facility_registry::{
            AdministrativeAreas, Area, District, parse_nhfr_csv, plan_import,
        };

        struct NoAudit;
        impl health_registries_app::AuditTrail<health_surrealdb::SurrealTx> for NoAudit {
            async fn written(
                &self,
                _tx: &mut health_surrealdb::SurrealTx,
                _actor: &str,
                _reason: &str,
                _json: &health_persistence::RawJson,
            ) -> Result<(), health_persistence::WriteError> {
                Ok(())
            }
            async fn recorded(
                &self,
                _tx: &mut health_surrealdb::SurrealTx,
                _actor: &str,
                _reason: &str,
                _what: &str,
            ) -> Result<(), health_persistence::WriteError> {
                Ok(())
            }
        }

        let connection = Connection::open(&Settings {
            target: Target::Memory,
            namespace: "central".into(),
            database: "places".into(),
        })
        .await
        .expect("open");
        migrate(&connection, MIGRATIONS).await.expect("migrate");
        let store = SurrealStore::new(connection.clone(), Arc::new(SystemClock));
        let areas = AdministrativeAreas {
            national: Some("Ministry of Health".into()),
            regions: vec![Area {
                code: "region-central".into(),
                name: "Central".into(),
            }],
            districts: vec![
                District {
                    code: "district-kampala".into(),
                    name: "Kampala".into(),
                    region: "region-central".into(),
                },
                District {
                    code: "district-wakiso".into(),
                    name: "Wakiso".into(),
                    region: "region-central".into(),
                },
            ],
        };
        let rows = parse_nhfr_csv(
            "nhfr_id,name,district,status,dhis2_uid\n\
             KAM013,Kisenyi HC IV,district-kampala,open,KisenyiH4a1\n\
             KAM020,Kawempe HC III,district-kampala,open,KawempeH3b2\n\
             WAK001,Wakiso HC IV,district-wakiso,open,\n",
        )
        .expect("rows");
        let plan =
            plan_import(&health_facility_registry::Places::default(), &areas, &rows).expect("plan");
        health_registries_app::places::apply_import(&store, &NoAudit, "test", &plan)
            .await
            .expect("import");
        connection
    }

    /// ADR 0094 (#869): a user with a role at a district signs in for it, their token says so,
    /// their area lists the district's facilities, and they read no patient-level records even
    /// though their role maps to `Patient.rs`; a facility session is as before.
    #[tokio::test]
    async fn a_district_session_has_an_area_and_reads_no_patients() {
        let connection = sample_places().await;

        let key = [6u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": { "district": ["Patient.rs", "Organization.rs"], "clinician": ["Patient.crs"] },
            "labels": [],
        }))
        .expect("policy");
        provision_at(
            &connection,
            &key,
            &policy,
            "okot",
            &["district"],
            "district-kampala",
        )
        .await;
        provision(&connection, &key, &policy, "nakato", &["clinician"]).await;
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));
        let claims = |bearer: &str| -> serde_json::Value {
            let payload = bearer
                .rsplit(' ')
                .next()
                .and_then(|t| t.split('.').nth(1))
                .expect("payload");
            serde_json::from_slice(
                &base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload)
                    .expect("base64"),
            )
            .expect("claims")
        };

        let district = sign_in(&app, "okot").await;
        assert_eq!(claims(&district)["facility"], "district-kampala");
        assert_eq!(claims(&district)["place-level"], "district");
        let (status, body, _) =
            send(&app, authorized("GET", "/api/places/area", &district, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let area: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(area["level"], "district");
        assert_eq!(area["place"]["name"], "Kampala");
        assert_eq!(area["facilities"], serde_json::json!(["KAM013", "KAM020"]));
        let (status, body, _) =
            send(&app, authorized("GET", "/api/session", &district, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"place_level\":\"district\""), "{body}");
        // Patient-level reads and searches are refused, whatever the role maps to.
        for path in ["/fhir/Patient", "/fhir/Observation"] {
            let (status, body, _) = send(&app, authorized("GET", path, &district, None)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        }
        let (status, body, _) = send(
            &app,
            authorized(
                "GET",
                "/fhir/Patient/018f0000-0000-7000-8000-000000000000",
                &district,
                None,
            ),
        )
        .await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
            "{status}: {body}"
        );
        // The registry stays open to it.
        let (status, body, _) = send(
            &app,
            authorized("GET", "/fhir/Organization", &district, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Importing needs places.manage.
        let (status, _, _) = send(
            &app,
            authorized("POST", "/api/places/nhfr/preview", &district, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // A facility session is as before: `place-level` says facility, and patients are read.
        let clinician = sign_in(&app, "nakato").await;
        assert_eq!(claims(&clinician)["facility"], "KAM013");
        assert_eq!(claims(&clinician)["place-level"], "facility");
        let (status, body, _) =
            send(&app, authorized("GET", "/fhir/Patient", &clinician, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/places/area", &clinician, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let area: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(area["level"], "facility");
        assert_eq!(area["facilities"], serde_json::json!(["KAM013"]));
    }

    /// HMIS reporting settings (#560; ADR 0069): the national HMIS lead sets a facility's org
    /// unit ID and the forms reported through the platform; an ID unknown to the NHFR is kept
    /// and flagged; a bad ID, a data set the instance lacks or a form without an org unit ID is
    /// refused; a district user sees its own facilities' settings and changes none.
    #[tokio::test]
    async fn a_facility_with_an_org_unit_id_unknown_to_the_nhfr_is_flagged() {
        use health_persistence::{Store as _, Transaction as _};
        let connection = sample_places().await;
        {
            let store = SurrealStore::new(connection.clone(), Arc::new(SystemClock));
            let mut tx = store.begin().await.expect("tx");
            tx.put_dhis2_metadata(
                include_str!("../../../../packages/reference-packages/dhis2/ehmis-metadata.json"),
                "test",
            )
            .await
            .expect("metadata");
            tx.commit().await.expect("commit");
        }
        let key = [6u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": { "hmis": ["places.manage", "reporting.view"], "district": ["reporting.view"] },
            "labels": [],
        }))
        .expect("policy");
        provision_at(&connection, &key, &policy, "lead", &["hmis"], "central").await;
        provision_at(
            &connection,
            &key,
            &policy,
            "okot",
            &["district"],
            "district-kampala",
        )
        .await;
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));
        let json = |body: &str| -> serde_json::Value { serde_json::from_str(body).expect("json") };
        let lead = sign_in(&app, "lead").await;

        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/places/reporting", &lead, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = json(&body);
        assert_eq!(listed["manage"], true);
        assert_eq!(listed["forms"][0]["id"], "Hmis105Smpl");
        let codes: Vec<&str> = listed["facilities"]
            .as_array()
            .expect("facilities")
            .iter()
            .filter_map(|f| f["code"].as_str())
            .collect();
        assert_eq!(codes, ["KAM013", "KAM020", "WAK001"]);
        assert_eq!(listed["facilities"][0]["nhfrOrgUnit"], "KisenyiH4a1");
        assert_eq!(listed["facilities"][0]["orgUnit"], serde_json::Value::Null);

        // The NHFR's ID, with HMIS 105 reported through the platform: nothing flagged.
        let (status, body, _) = send(
            &app,
            authorized(
                "PUT",
                "/api/places/reporting/KAM013",
                &lead,
                Some(serde_json::json!({ "orgUnit": "KisenyiH4a1", "forms": ["Hmis105Smpl"] })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(json(&body)["forms"], serde_json::json!(["Hmis105Smpl"]));
        assert_eq!(json(&body)["flags"], serde_json::json!([]));

        // An ID the NHFR does not list is kept, and flagged.
        let (status, body, _) = send(
            &app,
            authorized(
                "PUT",
                "/api/places/reporting/WAK001",
                &lead,
                Some(serde_json::json!({ "orgUnit": "Unknown0001", "forms": [] })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            json(&body)["flags"],
            serde_json::json!([{ "kind": "unknownToNhfr", "orgUnit": "Unknown0001" }])
        );

        // Refused: not a DHIS2 ID, a data set the instance lacks, a form with no org unit ID.
        for (setting, expected) in [
            (
                serde_json::json!({ "orgUnit": "bad id", "forms": [] }),
                "not a DHIS2 ID",
            ),
            (
                serde_json::json!({ "orgUnit": "KawempeH3b2", "forms": ["Hmis999Smpl"] }),
                "not a data set",
            ),
            (
                serde_json::json!({ "orgUnit": null, "forms": ["Hmis105Smpl"] }),
                "only once the facility has an org unit ID",
            ),
        ] {
            let (status, body, _) = send(
                &app,
                authorized("PUT", "/api/places/reporting/KAM020", &lead, Some(setting)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(body.contains(expected), "{expected}: {body}");
        }

        // A district user sees its own facilities' settings, and changes none.
        let district = sign_in(&app, "okot").await;
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/places/reporting", &district, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = json(&body);
        assert_eq!(listed["manage"], false);
        assert_eq!(listed["facilities"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            listed["facilities"][0]["forms"],
            serde_json::json!(["Hmis105Smpl"])
        );
        let (status, _, _) = send(
            &app,
            authorized(
                "PUT",
                "/api/places/reporting/KAM020",
                &district,
                Some(serde_json::json!({ "orgUnit": "KawempeH3b2", "forms": [] })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// Population Estimates (#553; ADR 0071): the HMIS lead's CSV is checked against the
    /// registry, a row with an unknown place code refusing the file with the row named; a good
    /// file answers the draft's estimates with its figures and each district's totals, derived
    /// types included. It needs `metadata.author`.
    #[tokio::test]
    async fn the_hmis_lead_previews_population_estimates_against_the_registry() {
        let connection = sample_places().await;
        let key = [6u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": { "hmis": ["metadata.author"], "clinician": ["Patient.crs"] },
            "labels": [],
        }))
        .expect("policy");
        provision_at(&connection, &key, &policy, "lead", &["hmis"], "central").await;
        provision(&connection, &key, &policy, "nakato", &["clinician"]).await;
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));

        let estimates = serde_json::json!({
            "$schema": "https://carapai.github.io/people-centered-healthcare/fhir/schema/population/1",
            "year": 2026,
            "types": [
                { "code": "total-population", "title": "Total population" },
                { "code": "expected-pregnancies", "title": "Expected pregnancies",
                  "derivedFrom": "total-population", "percent": "5" }
            ],
            "figures": []
        });
        let preview =
            |csv: &str| Some(serde_json::json!({ "csv": csv, "estimates": estimates.clone() }));
        let lead = sign_in(&app, "lead").await;
        let (status, body, _) = send(
            &app,
            authorized(
                "POST",
                "/api/places/population/preview",
                &lead,
                preview(
                    "place,total-population
KAM013,40000
KAM999,1000
",
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let refused: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(
            refused["problems"],
            serde_json::json!([
                "row 3: the place KAM999 is not in the facility registry or the NHFR"
            ])
        );

        let (status, body, _) = send(
            &app,
            authorized(
                "POST",
                "/api/places/population/preview",
                &lead,
                preview(
                    "place,total-population
KAM013,40000
KAM020,60000
district-wakiso,300000
",
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let previewed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(previewed["figures"], 3);
        assert_eq!(previewed["problems"], serde_json::json!([]));
        assert_eq!(previewed["estimates"]["$schema"], estimates["$schema"]);
        assert_eq!(
            previewed["estimates"]["figures"][2],
            serde_json::json!({ "place": "district-wakiso", "type": "total-population", "value": 300000 })
        );
        assert_eq!(
            previewed["districts"],
            serde_json::json!([
                { "code": "district-kampala", "name": "Kampala", "region": "region-central",
                  "totals": [
                      { "type": "total-population", "title": "Total population", "annual": "100000" },
                      { "type": "expected-pregnancies", "title": "Expected pregnancies", "annual": "5000" }
                  ] },
                { "code": "district-wakiso", "name": "Wakiso", "region": "region-central",
                  "totals": [
                      { "type": "total-population", "title": "Total population", "annual": "300000" },
                      { "type": "expected-pregnancies", "title": "Expected pregnancies", "annual": "15000" }
                  ] }
            ])
        );

        // Someone outside the Studio may not import.
        let clinician = sign_in(&app, "nakato").await;
        let (status, _, _) = send(
            &app,
            authorized(
                "POST",
                "/api/places/population/preview",
                &clinician,
                preview(
                    "place,total-population
",
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// Role assignment at a place (#873; ADR 0094): a national administrator assigns a role at a
    /// district to a user who holds none, and that user signs in for the district; the
    /// assignment is listed, refused outside the administrator's area, for an undefined role or
    /// an unknown user, and to someone without `access.administer`; withdrawing it removes it.
    #[tokio::test]
    async fn an_administrator_assigns_a_role_at_a_district_and_its_user_signs_in_for_it() {
        let connection = sample_places().await;
        let key = [6u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": {
                "access": ["access.administer", "places.manage"],
                "district": ["Organization.rs"],
                "clinician": ["Patient.crs"],
            },
            "labels": [],
        }))
        .expect("policy");
        // Each administrator also holds the roles they grant (#888).
        provision_at(
            &connection,
            &key,
            &policy,
            "amina",
            &["access", "district"],
            "central",
        )
        .await;
        provision_at(
            &connection,
            &key,
            &policy,
            "kato",
            &["access", "clinician"],
            "district-wakiso",
        )
        .await;
        provision(&connection, &key, &policy, "nakato", &["clinician"]).await;
        // A user with an account and no role anywhere yet.
        {
            use health_identity::{AccountId, AccountStatus, Lockout, LoginAccount};
            let store = SurrealAuthStore::new(
                SurrealStore::new(connection.clone(), Arc::new(SystemClock)),
                SessionPolicy::default().hard_cap,
            );
            let account = AccountId(uuid::Uuid::now_v7());
            store
                .put_account(&LoginAccount {
                    id: account,
                    username: "okello".into(),
                    credential: Credentials::new(Vec::new())
                        .expect("credentials")
                        .credential(account, "correct horse battery")
                        .expect("hash"),
                    status: AccountStatus::Active,
                    lockout: Lockout::default(),
                })
                .await
                .expect("account");
        }
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));
        let json = |body: &str| -> serde_json::Value { serde_json::from_str(body).expect("json") };

        let admin = sign_in(&app, "amina").await;
        // The roles and the administrator's area.
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/options", &admin, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let options = json(&body);
        assert_eq!(
            options["roles"],
            serde_json::json!(["access", "clinician", "district"])
        );
        let codes: Vec<&str> = options["places"]
            .as_array()
            .expect("places")
            .iter()
            .filter_map(|p| p["code"].as_str())
            .collect();
        assert_eq!(codes.first(), Some(&"central"), "{codes:?}");
        assert!(codes.contains(&"district-kampala") && codes.contains(&"KAM013"));

        let assign = |bearer: &str, user: &str, place: &str, roles: serde_json::Value| {
            authorized(
                "PUT",
                &format!("/api/assignments/users/{user}/{place}"),
                bearer,
                Some(serde_json::json!({ "roles": roles })),
            )
        };
        let (status, body, _) = send(
            &app,
            assign(
                &admin,
                "okello",
                "district-kampala",
                serde_json::json!(["district"]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/users/okello", &admin, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let held = json(&body);
        assert_eq!(held["assignments"][0]["place"]["code"], "district-kampala");
        assert_eq!(held["assignments"][0]["place"]["level"], "district");
        assert_eq!(
            held["assignments"][0]["roles"],
            serde_json::json!(["district"])
        );
        assert_eq!(held["assignments"][0]["manageable"], true);

        // The user signs in for the district, an area session.
        let okello = sign_in(&app, "okello").await;
        let (status, body, _) =
            send(&app, authorized("GET", "/api/places/area", &okello, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let area = json(&body);
        assert_eq!(area["code"], "district-kampala");
        assert_eq!(area["level"], "district");
        assert_eq!(area["facilities"], serde_json::json!(["KAM013", "KAM020"]));

        // Refusals: an undefined role, an unknown user, a place the registry does not hold.
        let (status, body, _) = send(
            &app,
            assign(
                &admin,
                "okello",
                "district-kampala",
                serde_json::json!(["chief"]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body, _) = send(
            &app,
            assign(
                &admin,
                "nobody",
                "district-kampala",
                serde_json::json!(["district"]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body, _) = send(
            &app,
            assign(
                &admin,
                "okello",
                "district-nowhere",
                serde_json::json!(["district"]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // A district's administrator assigns only within their district.
        let wakiso = sign_in(&app, "kato").await;
        for place in ["district-kampala", "KAM013", "central"] {
            let (status, body, _) = send(
                &app,
                assign(&wakiso, "okello", place, serde_json::json!(["district"])),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{place}: {body}");
        }
        let (status, body, _) = send(
            &app,
            assign(
                &wakiso,
                "okello",
                "WAK001",
                serde_json::json!(["clinician"]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/users/okello", &wakiso, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let manageable: Vec<(String, bool)> = json(&body)["assignments"]
            .as_array()
            .expect("assignments")
            .iter()
            .map(|a| {
                (
                    a["place"]["code"].as_str().unwrap_or_default().to_owned(),
                    a["manageable"].as_bool().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            manageable,
            vec![
                ("WAK001".to_owned(), true),
                ("district-kampala".to_owned(), false)
            ]
        );
        // Someone without access.administer is refused.
        let clinician = sign_in(&app, "nakato").await;
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/options", &clinician, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Withdrawing the district leaves the facility role.
        for (place, expected) in [
            ("district-kampala", StatusCode::NO_CONTENT),
            ("district-kampala", StatusCode::NOT_FOUND),
        ] {
            let (status, body, _) = send(
                &app,
                authorized(
                    "DELETE",
                    &format!("/api/assignments/users/okello/{place}"),
                    &admin,
                    None,
                ),
            )
            .await;
            assert_eq!(status, expected, "{body}");
        }
        let (_, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/users/okello", &admin, None),
        )
        .await;
        let left = json(&body);
        assert_eq!(
            left["assignments"].as_array().map(Vec::len),
            Some(1),
            "{body}"
        );
        assert_eq!(left["assignments"][0]["place"]["code"], "WAK001");

        // The NHFR import takes the CSV in JSON from the client too.
        let (status, body, _) = send(
            &app,
            authorized(
                "POST",
                "/api/places/nhfr/preview",
                &admin,
                Some(serde_json::json!({ "file": "nhfr_id" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("the body names no csv"), "{body}");
        let (status, body, _) = send(
            &app,
            authorized(
                "POST",
                "/api/places/nhfr/preview",
                &admin,
                Some(serde_json::json!({
                    "csv": "nhfr_id,name,district,status\nKAM013,Kisenyi HC IV,district-kampala,open\n"
                })),
            ),
        )
        .await;
        // Read: this central keeps no packages, so the districts cannot be checked.
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("central keeps no packages"), "{body}");
    }

    #[tokio::test]
    async fn an_administrator_grants_only_permissions_they_hold() {
        let connection = sample_places().await;
        let key = [7u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": {
                "access": ["access.administer", "places.manage"],
                "registrar": ["access.administer", "Patient.r"],
                "reader": ["Patient.r"],
                "district": ["Organization.rs"],
            },
            "labels": [],
        }))
        .expect("policy");
        // An administrator without places.manage.
        provision_at(
            &connection,
            &key,
            &policy,
            "amina",
            &["registrar"],
            "central",
        )
        .await;
        provision(&connection, &key, &policy, "nakato", &["reader"]).await;
        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection.clone(), &settings).expect("routes"));
        let admin = sign_in(&app, "amina").await;
        let assign = |roles: serde_json::Value| {
            authorized(
                "PUT",
                "/api/assignments/users/nakato/KAM013",
                &admin,
                Some(serde_json::json!({ "roles": roles })),
            )
        };

        // A role carrying places.manage is refused, naming the permission and the role.
        let (status, body, _) = send(&app, assign(serde_json::json!(["reader", "access"]))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let refusal: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(refusal["permission"], "places.manage", "{body}");
        assert_eq!(refusal["role"], "access", "{body}");
        assert!(
            refusal["detail"]
                .as_str()
                .is_some_and(|d| d.contains("places.manage")),
            "{body}"
        );
        // So is one carrying more of a resource than the administrator holds.
        let (status, body, _) = send(&app, assign(serde_json::json!(["district"]))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("Organization.rs"), "{body}");
        // Nothing changed: nakato still holds reader alone.
        let (_, body, _) = send(
            &app,
            authorized("GET", "/api/assignments/users/nakato", &admin, None),
        )
        .await;
        let held: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(
            held["assignments"][0]["roles"],
            serde_json::json!(["reader"])
        );

        // Roles whose permissions the administrator all holds are granted.
        let (status, body, _) =
            send(&app, assign(serde_json::json!(["reader", "registrar"]))).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // The refusals are audited, as failures naming the permission.
        let fhir = FhirServer::new(
            SurrealStore::new(connection, Arc::new(SystemClock)),
            "https://central.test/fhir",
            Arc::new(Unrestricted),
        )
        .router();
        let request = Request::get("/AuditEvent?_count=100")
            .body(Body::empty())
            .expect("request");
        let (_, body, _) = send(&fhir, request).await;
        let bundle: serde_json::Value = serde_json::from_str(&body).expect("json");
        let assignments: Vec<&serde_json::Value> = bundle["entry"]
            .as_array()
            .map(|e| e.iter().map(|e| &e["resource"]).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["code"]["coding"][0]["code"] == "role-assignment")
            .collect();
        let refused: Vec<&&serde_json::Value> = assignments
            .iter()
            .filter(|e| e["outcome"]["code"]["code"] == "4")
            .collect();
        assert_eq!(refused.len(), 2, "{body}");
        assert!(
            refused
                .iter()
                .any(|e| e["outcome"]["detail"].to_string().contains("places.manage")),
            "{body}"
        );
        assert_eq!(
            assignments
                .iter()
                .filter(|e| e["outcome"]["code"]["code"] == "0")
                .count(),
            1,
            "{body}"
        );
    }

    /// Provisions `username` at KAM013 with `roles`, as the workforce registry will.
    async fn provision(
        connection: &Connection,
        key: &[u8; 32],
        policy: &AccessPolicy,
        username: &str,
        roles: &[&str],
    ) {
        provision_at(connection, key, policy, username, roles, "KAM013").await;
    }

    /// Provisions `username` with `roles` held at the place `place` (ADR 0094).
    async fn provision_at(
        connection: &Connection,
        key: &[u8; 32],
        policy: &AccessPolicy,
        username: &str,
        roles: &[&str],
        place: &str,
    ) {
        use health_auth::SnapshotSigner;
        use health_identity::snapshot::{PermissionSnapshot, RoleAssignment};
        use health_identity::{AccountId, AccountStatus, Lockout, LoginAccount};
        let store = SurrealAuthStore::new(
            SurrealStore::new(connection.clone(), Arc::new(SystemClock)),
            SessionPolicy::default().hard_cap,
        );
        let credentials = Credentials::new(Vec::new()).expect("credentials");
        let account = AccountId(uuid::Uuid::now_v7());
        store
            .put_account(&LoginAccount {
                id: account,
                username: username.into(),
                credential: credentials
                    .credential(account, "correct horse battery")
                    .expect("hash"),
                status: AccountStatus::Active,
                lockout: Lockout::default(),
            })
            .await
            .expect("account");
        let issued = health_time::Timestamp::now();
        let snapshot = PermissionSnapshot {
            account,
            facility: place.into(),
            roles: roles
                .iter()
                .map(|r| RoleAssignment {
                    role: (*r).into(),
                    locations: vec![],
                })
                .collect(),
            programs: vec![],
            issued_at: issued,
            not_after: SnapshotPolicy::default().not_after(issued),
            snapshot_version: 1,
        };
        let jws = SnapshotSigner::from_secret(key)
            .expect("key")
            .sign(&snapshot, &policy.roles)
            .expect("sign");
        store
            .put_snapshot(account, place, &jws)
            .await
            .expect("snapshot");
    }

    /// Signs `username` in: the `Authorization` header value.
    async fn sign_in(app: &Router, username: &str) -> String {
        let (_, _, location) = send(
            app,
            form(
                "/auth/authorize",
                &[
                    ("response_type", "code"),
                    ("client_id", "health-client"),
                    ("redirect_uri", "https://central.test/callback"),
                    ("scope", "openid"),
                    ("state", "s"),
                    (
                        "code_challenge",
                        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                    ),
                    ("code_challenge_method", "S256"),
                    ("username", username),
                    ("password", "correct horse battery"),
                ],
            ),
        )
        .await;
        let location = location.expect("redirect");
        let code = form_urlencoded::parse(location.split_once('?').expect("query").1.as_bytes())
            .find(|(k, _)| k == "code")
            .expect("code")
            .1
            .into_owned();
        let (status, body, _) = send(
            app,
            form(
                "/auth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", "https://central.test/callback"),
                    ("client_id", "health-client"),
                    (
                        "code_verifier",
                        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                    ),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tokens: serde_json::Value = serde_json::from_str(&body).expect("json");
        format!("Bearer {}", tokens["access_token"].as_str().expect("token"))
    }

    fn authorized(
        method: &str,
        path: &str,
        bearer: &str,
        body: Option<serde_json::Value>,
    ) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", bearer);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        request
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .expect("request")
    }

    #[tokio::test]
    async fn break_glass_opens_one_patient_audits_and_alerts_the_in_charge() {
        const ACT: &str = "http://terminology.hl7.org/CodeSystem/v3-ActCode";
        let connection = Connection::open(&Settings {
            target: Target::Memory,
            namespace: "central".into(),
            database: "glass".into(),
        })
        .await
        .expect("open");
        migrate(&connection, MIGRATIONS).await.expect("migrate");
        let key = [5u8; 32];
        let policy: AccessPolicy = serde_json::from_value(serde_json::json!({
            "roles": {
                "clinician": ["Patient.crs", "Observation.crs", "break-glass"],
                "in-charge": ["break-glass.alerts"],
                "privacy-officer": ["break-glass.review"],
            },
            "labels": [{ "system": ACT, "code": "HIV", "program": "hiv" }],
        }))
        .expect("policy");
        provision(&connection, &key, &policy, "nakato", &["clinician"]).await;
        provision(&connection, &key, &policy, "okello", &["in-charge"]).await;
        provision(&connection, &key, &policy, "achen", &["privacy-officer"]).await;
        // A patient with an HIV-labelled Observation, written as the system would.
        let admin = FhirServer::new(
            SurrealStore::new(connection.clone(), Arc::new(SystemClock)),
            "https://central.test/fhir",
            Arc::new(Unrestricted),
        )
        .router();
        let created = |body: serde_json::Value| {
            let admin = admin.clone();
            async move {
                let request =
                    Request::post(format!("/{}", body["resourceType"].as_str().expect("type")))
                        .header("content-type", "application/fhir+json")
                        .body(Body::from(body.to_string()))
                        .expect("request");
                let (status, body, _) = send(&admin, request).await;
                assert_eq!(status, StatusCode::CREATED, "{body}");
                serde_json::from_str::<serde_json::Value>(&body).expect("json")["id"]
                    .as_str()
                    .expect("id")
                    .to_owned()
            }
        };
        let patient = created(serde_json::json!({ "resourceType": "Patient" })).await;
        let observation = created(serde_json::json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "viral load" },
            "subject": { "reference": format!("Patient/{patient}") },
            "meta": { "security": [{ "system": ACT, "code": "HIV" }] },
        }))
        .await;

        let mut settings = settings();
        settings.login_page = None;
        settings.snapshot_keys = vec![key];
        settings.policy = Some(policy);
        let ready = Arc::new(OnceCell::new());
        let app = gate(Arc::clone(&ready));
        let _ = ready.set(routes(connection, &settings).expect("routes"));
        let clinician = sign_in(&app, "nakato").await;
        let in_charge = sign_in(&app, "okello").await;
        let privacy = sign_in(&app, "achen").await;
        // The in-charge's event stream, open before the grant.
        let stream = app
            .clone()
            .oneshot(authorized("GET", "/api/events", &in_charge, None))
            .await
            .expect("response");
        assert_eq!(stream.headers()["content-type"], "text/event-stream");
        let mut stream = stream.into_body();
        let read = format!("/fhir/Observation/{observation}");

        // Without break-glass the HIV record does not exist for this clinician.
        assert_eq!(
            send(&app, authorized("GET", &read, &clinician, None))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        // A reason and a justification are required.
        let glass = |justification: &str| serde_json::json!({ "patient": format!("Patient/{patient}"), "reason": "BTG", "justification": justification });
        let (status, _, _) = send(
            &app,
            authorized("POST", "/api/break-glass", &clinician, Some(glass(" "))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // The in-charge's role may not break glass.
        let (status, _, _) = send(
            &app,
            authorized(
                "POST",
                "/api/break-glass",
                &in_charge,
                Some(glass("unconscious")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body, _) = send(
            &app,
            authorized(
                "POST",
                "/api/break-glass",
                &clinician,
                Some(glass("unconscious on arrival")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let granted: serde_json::Value = serde_json::from_str(&body).expect("json");
        // One grant at a time, never extended.
        let (status, _, _) = send(
            &app,
            authorized("POST", "/api/break-glass", &clinician, Some(glass("again"))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        // Now the record opens.
        assert_eq!(
            send(&app, authorized("GET", &read, &clinician, None))
                .await
                .0,
            StatusCode::OK
        );

        // The in-charge sees the alert, and acknowledges it; the clinician may not see alerts.
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/break-glass/alerts", &in_charge, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let alerts: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(alerts.as_array().map(Vec::len), Some(1));
        assert_eq!(alerts[0]["justification"], "unconscious on arrival");
        assert_eq!(alerts[0]["id"], granted["id"]);
        assert_eq!(
            send(
                &app,
                authorized("GET", "/api/break-glass/alerts", &clinician, None)
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let acknowledge = format!(
            "/api/break-glass/alerts/{}/acknowledge",
            granted["id"].as_str().expect("id")
        );
        assert_eq!(
            send(&app, authorized("POST", &acknowledge, &in_charge, None))
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, body, _) = send(
            &app,
            authorized("GET", "/api/break-glass/alerts", &in_charge, None),
        )
        .await;
        assert_eq!(body, "[]");

        // The grant reached the in-charge's open stream as an invalidation hint.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), stream.frame())
            .await
            .expect("a hint in time")
            .expect("frame")
            .expect("ok");
        let text = String::from_utf8(frame.into_data().expect("data").to_vec()).expect("utf8");
        assert!(
            text.contains("\"worklist\":\"break-glass-alerts\""),
            "{text}"
        );

        // The privacy officer reviews it; other roles may not.
        let (status, body, _) = send(
            &app,
            authorized("GET", "/api/break-glass/reviews", &privacy, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pending: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(pending.as_array().map(Vec::len), Some(1));
        assert_eq!(pending[0]["overdue"], false);
        assert_eq!(
            send(
                &app,
                authorized("GET", "/api/break-glass/reviews", &in_charge, None)
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let decide = format!(
            "/api/break-glass/reviews/{}",
            granted["id"].as_str().expect("id")
        );
        let (status, _, _) = send(
            &app,
            authorized(
                "POST",
                &decide,
                &privacy,
                Some(serde_json::json!({ "decision": "inappropriate" })),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "an inappropriate access needs a note"
        );
        let (status, _, _) = send(&app, authorized("POST", &decide, &privacy, Some(serde_json::json!({ "decision": "appropriate", "note": "confirmed with the ward" })))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = send(
            &app,
            authorized(
                "POST",
                &decide,
                &privacy,
                Some(serde_json::json!({ "decision": "appropriate" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a review is made once");
        let (_, body, _) = send(
            &app,
            authorized("GET", "/api/break-glass/reviews", &privacy, None),
        )
        .await;
        assert_eq!(body, "[]");

        // The grant and the read under it are both audited with BTG, and the review is audited.
        let request = Request::get("/AuditEvent?_count=100")
            .body(Body::empty())
            .expect("request");
        let (_, body, _) = send(&admin, request).await;
        let bundle: serde_json::Value = serde_json::from_str(&body).expect("json");
        let events: Vec<&serde_json::Value> = bundle["entry"]
            .as_array()
            .map(|e| e.iter().map(|e| &e["resource"]).collect())
            .unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|e| e["code"]["coding"][0]["code"] == "BTG"),
            "{body}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["code"]["coding"][0]["code"] == "read"
                    && e["authorization"].to_string().contains("BTG")),
            "{body}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["entity"].to_string().contains("break-glass/")),
            "{body}"
        );
    }

    #[test]
    fn every_facility_scope_type_is_searchable_by_its_facility() {
        let tag = serde_json::json!({
            "resourceType": "SearchParameter",
            "url": "http://hl7.org/fhir/SearchParameter/Resource-tag",
            "code": "_tag",
            "base": ["Resource"],
            "type": "token",
            "expression": "Resource.meta.tag",
        });
        let catalog = health_fhir_search::Catalog::from_definitions(std::iter::once(&tag));
        let mut registry = health_fhir_search::Registry::new(jiff::tz::Offset::UTC);
        let failed: Vec<&str> = health_access_policy::FACILITY_SCOPE_TYPES
            .iter()
            .copied()
            .filter(|t| {
                registry
                    .support(&catalog, t, "_tag", health_fhir_search::ParamState::Active)
                    .is_err()
            })
            .collect();
        assert!(failed.is_empty(), "{failed:?}");
        let _ = search_registry();
    }

    #[test]
    fn a_package_s_new_search_parameter_reindexes_before_it_is_searched() {
        use health_fhir_search::ParamState;
        let birthdate = serde_json::json!({
            "resourceType": "SearchParameter",
            "url": "http://health.go.ug/fhir/SearchParameter/Patient-birthdate",
            "code": "birthdate", "base": ["Patient"], "type": "date",
            "expression": "Patient.birthDate"
        });
        let (registry, reindex) = registry_with(std::slice::from_ref(&birthdate), None);
        assert_eq!(
            registry.get("Patient", "birthdate").map(|s| s.state),
            Some(ParamState::Reindexing)
        );
        assert_eq!(reindex.get("Patient"), Some(&vec!["birthdate".to_owned()]));
        // Built-in parameters stay searchable.
        assert_eq!(
            registry.get("Patient", "family").map(|s| s.state),
            Some(ParamState::Active)
        );

        // Once reindexed, the next set keeps it searchable without another backfill.
        let mut searched = registry.clone();
        assert!(searched.activate("Patient", "birthdate"));
        let (again, reindex) = registry_with(std::slice::from_ref(&birthdate), Some(&searched));
        assert_eq!(
            again.get("Patient", "birthdate").map(|s| s.state),
            Some(ParamState::Active)
        );
        assert!(reindex.is_empty());

        // A set without the package drops it; a built-in it repeats is not reindexed.
        assert!(
            registry_with(&[], Some(&searched))
                .0
                .get("Patient", "birthdate")
                .is_none()
        );
        let family = serde_json::json!({
            "resourceType": "SearchParameter",
            "url": "http://health.go.ug/fhir/SearchParameter/Patient-family",
            "code": "family", "base": ["Patient"], "type": "string",
            "expression": "Patient.name.family"
        });
        assert!(registry_with(&[family], None).1.is_empty());
    }

    #[test]
    fn key_files_are_hex_lines_active_first() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("keys");
        std::fs::write(
            &path,
            format!("# active\n{}\n\n{}\n", "09".repeat(32), "08".repeat(32)),
        )
        .expect("write");
        assert_eq!(read_keys(&path), Ok(vec![[9u8; 32], [8u8; 32]]));
        std::fs::write(&path, "zz\n").expect("write");
        assert!(read_keys(&path).is_err());
        std::fs::write(&path, "0909\n").expect("write");
        assert!(read_keys(&path).is_err());
        std::fs::write(&path, "# nothing\n").expect("write");
        assert!(read_keys(&path).is_err());
    }

    #[test]
    fn the_pepper_file_is_a_32_byte_hex_key() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("pepper");
        std::fs::write(&path, format!("{}\n", "07".repeat(32))).expect("write");
        assert_eq!(read_pepper(&path), Ok([7u8; 32]));
        for bad in ["pepper", "0707", &"zz".repeat(32)] {
            std::fs::write(&path, bad).expect("write");
            assert!(read_pepper(&path).is_err(), "{bad}");
        }
    }
}
