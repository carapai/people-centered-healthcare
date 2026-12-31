//! Facility settings through central's lifecycle (ADR 0067; #833): presentation and operational
//! changes are published and activated at once with the admin as their approver, clinically
//! visible ones wait in a request for a reviewer, and a base package's minor version may not
//! narrow or remove an override point.

use std::sync::Arc;

use health_configuration::activation::{Chain, Scope};
use health_configuration::lifecycle::{Stage, Step};
use health_configuration::overrides::{RequestStatus, SettingChange, Value as Setting};
use health_files::FsBlobStore;
use health_packages::Schemas;
use health_packages::overrides::OVERRIDE_POINTS_SCHEMA;
use health_pki::{Authority, new_key, request};
use health_publication::{Error, Files, LocalSigner, NoSandbox, Publications};
use health_surrealdb::{Connection, MIGRATIONS, Settings, SurrealStore, Target, migrate};
use health_time::{FixedClock, Timestamp};
use serde_json::{Value, json};

struct Central {
    publications: Publications,
    signer: LocalSigner,
    _blobs: tempfile::TempDir,
}

fn at(text: &str) -> Timestamp {
    text.parse().expect("timestamp")
}

async fn central() -> Central {
    let connection = Connection::open(&Settings {
        target: Target::Memory,
        namespace: "central".into(),
        database: "main".into(),
    })
    .await
    .expect("open");
    migrate(&connection, MIGRATIONS).await.expect("migrate");
    let clock = Arc::new(FixedClock::new(at("2026-11-04T09:00:00Z")));
    let root = Authority::root("Uganda Health Root", at("2026-01-01T00:00:00Z")).expect("root");
    let key = new_key().expect("key");
    let issued = root
        .issue_publication(
            &request(&key, "MoH publication signing").expect("request"),
            "MoH publication signing",
            at("2026-06-01T00:00:00Z"),
        )
        .expect("publication certificate");
    let dir = tempfile::tempdir().expect("tempdir");
    let blobs = FsBlobStore::open(dir.path()).expect("blobs");
    let store = SurrealStore::new(connection, clock.clone());
    Central {
        publications: Publications::new(
            store,
            blobs,
            clock,
            Schemas::platform(),
            Arc::new(NoSandbox),
            "central",
        ),
        signer: LocalSigner::from_pem(&key.serialize_pem(), issued.pem()).expect("signer"),
        _blobs: dir,
    }
}

fn file(path: &str, value: &Value) -> (String, Vec<u8>) {
    (path.to_owned(), value.to_string().into_bytes())
}

fn package(name: &str, version: &str, kind: &str) -> [(String, Vec<u8>); 2] {
    [
        file(
            "package.json",
            &json!({
                "name": name, "version": version, "fhirVersions": ["5.0.0"],
                "kind": kind, "platform": { "minSoftware": "0.3.0", "formatVersion": 1 }
            }),
        ),
        file(
            "Library-manifest.json",
            &json!({
                "resourceType": "Library", "id": "manifest",
                "url": format!("http://health.go.ug/fhir/Library/{name}-manifest"),
                "version": version, "status": "active", "type": { "text": "asset-collection" }
            }),
        ),
    ]
}

/// `ug.moh.anc@version`: worklist columns in any order (presentation), and tracing after a
/// missed visit in `minimum`–28 days (clinically visible).
fn anc(version: &str, minimum: i64) -> Files {
    let mut files = Files::from(package("ug.moh.anc", version, "program"));
    files.extend([file(
        "configuration/override-points.json",
        &json!({
            "$schema": OVERRIDE_POINTS_SCHEMA,
            "points": [
                {
                    "key": "worklist.columns", "type": "order",
                    "default": ["name", "age", "waiting"],
                    "allowed": { "values": ["name", "age", "waiting"] }, "class": "presentation"
                },
                {
                    "key": "tracing.missed-visit-days", "type": "integer", "default": minimum,
                    "allowed": { "minimum": minimum, "maximum": 28 }, "class": "clinically-visible"
                }
            ]
        }),
    )]);
    files
}

async fn submit(central: &Central, files: &Files, id: &str) -> (Stage, String) {
    let publications = &central.publications;
    publications.draft(files, "ann").await.expect("draft");
    let submitted = publications.submit(id, "ann").await.expect("submit");
    let (_, records) = publications.lifecycle(id).await.expect("records");
    (
        submitted.stage,
        serde_json::to_string(&records).expect("json"),
    )
}

/// Publishes `ug.moh.anc@version` and activates it nationally.
async fn base(central: &Central, version: &str, minimum: i64) {
    let id = format!("ug.moh.anc@{version}");
    let (stage, records) = submit(central, &anc(version, minimum), &id).await;
    assert_eq!(stage, Stage::Review, "{records}");
    let publications = &central.publications;
    publications.review(&id, "rita").await.expect("review");
    publications.approve(&id, "bob").await.expect("approve");
    publications.approve(&id, "cara").await.expect("approve");
    let published = publications
        .publish(&id, "ops", &central.signer)
        .await
        .expect("publish");
    publications
        .activate(
            "ug.moh.anc",
            &published.version,
            Scope::National,
            None,
            "ops",
            None,
        )
        .await
        .expect("activate");
}

fn kam() -> Scope {
    Scope::Facility {
        facility: "KAM013".into(),
    }
}

fn chain() -> Chain {
    Chain {
        district: Some("district-kampala".into()),
        facility: Some("KAM013".into()),
        programs: Default::default(),
    }
}

fn change(key: &str, value: Option<Setting>) -> SettingChange {
    SettingChange {
        package: "ug.moh.anc".into(),
        key: key.into(),
        value,
    }
}

fn columns() -> Setting {
    Setting::Codes(vec!["waiting".into(), "name".into(), "age".into()])
}

#[tokio::test]
async fn a_presentation_override_applies_at_once_with_the_admin_as_approver() {
    let central = central().await;
    base(&central, "2.0.0", 14).await;
    let publications = &central.publications;

    let applied = publications
        .change_settings(
            &kam(),
            &chain(),
            &[change("worklist.columns", Some(columns()))],
            "fay",
            &central.signer,
        )
        .await
        .expect("applied");
    assert!(applied.request.is_none());
    let published = applied.published.expect("published");
    assert_eq!(published.id, "ug.facility.kam013@1.0.0");
    assert_eq!(published.authors, ["fay"]);
    assert_eq!(published.reviewer.as_deref(), Some("fay"));
    assert_eq!(published.approvers, ["fay"]);
    let (_, records) = publications
        .lifecycle("ug.facility.kam013@1.0.0")
        .await
        .expect("records");
    assert!(
        records
            .iter()
            .any(|r| r.step == Step::Approved && r.by == "fay")
    );

    // It is activated at KAM013 at once, and the page shows it.
    let activations = publications.activations().await.expect("activations");
    assert!(
        activations
            .iter()
            .any(|a| a.activation.package == "ug.facility.kam013" && a.activation.scope == kam())
    );
    let page = publications
        .scope_settings(&kam(), &chain())
        .await
        .expect("page");
    assert_eq!(page.package.as_deref(), Some("ug.facility.kam013"));
    let point = page
        .points
        .iter()
        .find(|p| p.point.key == "worklist.columns")
        .expect("point");
    assert_eq!(point.value, Some(columns()));
    assert_eq!(page.points.len(), 2);

    // The next change is the next minor version, and removing the setting is a change too.
    let again = publications
        .change_settings(
            &kam(),
            &chain(),
            &[change("worklist.columns", None)],
            "fay",
            &central.signer,
        )
        .await
        .expect("applied");
    assert_eq!(
        again.published.expect("published").id,
        "ug.facility.kam013@1.1.0"
    );

    // A key the base does not declare, or a value it does not allow, changes nothing.
    for wrong in [
        change("triage.skip-vitals", Some(Setting::Boolean(true))),
        change(
            "worklist.columns",
            Some(Setting::Codes(vec!["name".into()])),
        ),
    ] {
        let refused = publications
            .change_settings(&kam(), &chain(), &[wrong], "fay", &central.signer)
            .await;
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    }
}

#[tokio::test]
async fn a_clinically_visible_override_stays_pending_until_approved() {
    let central = central().await;
    base(&central, "2.0.0", 14).await;
    let publications = &central.publications;

    // In one batch: the columns apply at once, the tracing days wait.
    let applied = publications
        .change_settings(
            &kam(),
            &chain(),
            &[
                change("worklist.columns", Some(columns())),
                change("tracing.missed-visit-days", Some(Setting::Integer(21))),
            ],
            "fay",
            &central.signer,
        )
        .await
        .expect("applied");
    assert_eq!(
        applied.published.expect("published").id,
        "ug.facility.kam013@1.0.0"
    );
    let request = applied.request.expect("a request");
    assert_eq!(request.status, RequestStatus::Pending);
    assert_eq!(request.changes.len(), 1);

    // Until approved, the facility's tracing days are not set, and the request is pending.
    let page = publications
        .scope_settings(&kam(), &chain())
        .await
        .expect("page");
    let tracing = page
        .points
        .iter()
        .find(|p| p.point.key == "tracing.missed-visit-days")
        .expect("point");
    assert_eq!(tracing.value, None);
    assert_eq!(page.pending, std::slice::from_ref(&request));
    assert_eq!(
        publications
            .pending_override_requests()
            .await
            .expect("pending")
            .len(),
        1
    );

    // Whoever asked may not approve it; nor may a rejection go without a reason.
    let own = publications
        .approve_override_request(&request.id, &chain(), "fay", &central.signer)
        .await;
    assert!(matches!(own, Err(Error::Invalid(_))), "{own:?}");
    let reasonless = publications
        .reject_override_request(&request.id, "rita", " ")
        .await;
    assert!(
        matches!(reasonless, Err(Error::Invalid(_))),
        "{reasonless:?}"
    );

    // A reviewer approves it: it applies on top of the columns, as the next version.
    let approved = publications
        .approve_override_request(&request.id, &chain(), "rita", &central.signer)
        .await
        .expect("approved");
    assert_eq!(approved.status, RequestStatus::Approved);
    assert_eq!(
        approved.published.as_deref(),
        Some("ug.facility.kam013@1.1.0")
    );
    let (published, _) = publications
        .package("ug.facility.kam013@1.1.0")
        .await
        .expect("published");
    assert_eq!(published.authors, ["fay"]);
    assert_eq!(published.approvers, ["rita"]);
    let page = publications
        .scope_settings(&kam(), &chain())
        .await
        .expect("page");
    let value = |key: &str| {
        page.points
            .iter()
            .find(|p| p.point.key == key)
            .and_then(|p| p.value.clone())
    };
    assert_eq!(
        value("tracing.missed-visit-days"),
        Some(Setting::Integer(21))
    );
    assert_eq!(value("worklist.columns"), Some(columns()));
    assert!(page.pending.is_empty());

    // It is decided once.
    let twice = publications
        .reject_override_request(&request.id, "bob", "too late")
        .await;
    assert!(matches!(twice, Err(Error::Conflict(_))), "{twice:?}");
}

#[tokio::test]
async fn publishing_a_base_minor_version_that_narrows_or_removes_an_override_point_is_refused() {
    let central = central().await;
    base(&central, "2.0.0", 14).await;

    let (stage, records) = submit(&central, &anc("2.1.0", 21), "ug.moh.anc@2.1.0").await;
    assert_eq!(stage, Stage::Draft);
    assert!(
        records.contains(
            "the override point tracing.missed-visit-days is narrowed, which needs a major version, but 2.1.0 is a minor bump from 2.0.0"
        ),
        "{records}"
    );

    let mut removed = Files::from(package("ug.moh.anc", "2.1.1", "program"));
    removed.extend([file(
        "configuration/override-points.json",
        &json!({ "$schema": OVERRIDE_POINTS_SCHEMA, "points": [] }),
    )]);
    let (stage, records) = submit(&central, &removed, "ug.moh.anc@2.1.1").await;
    assert_eq!(stage, Stage::Draft);
    assert!(
        records.contains("the override point worklist.columns is removed"),
        "{records}"
    );

    // As a major version it goes through.
    let (stage, records) = submit(&central, &anc("3.0.0", 21), "ug.moh.anc@3.0.0").await;
    assert_eq!(stage, Stage::Review, "{records}");
}
