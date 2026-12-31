//! The Facility settings API over the real lifecycle (#833; ADR 0067): a facility admin with
//! `configuration.override` applies a presentation override at once, someone without it is
//! refused, and a clinically visible override waits for a district reviewer.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::Request as HttpRequest;
use health_access_policy::Permissions;
use health_facility_registry::{
    AdministrativeAreas, Area, District, Places, parse_nhfr_csv, plan_import,
};
use health_files::FsBlobStore;
use health_packages::Schemas;
use health_packages::overrides::OVERRIDE_POINTS_SCHEMA;
use health_pki::{Authority, new_key, request};
use health_publication::{Files, NoSandbox};
use health_surrealdb::{Connection, MIGRATIONS, Settings, Target, migrate};
use health_time::SystemClock;
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

use super::*;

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

struct Central {
    store: SurrealStore,
    publications: Publications,
    signer: Arc<LocalSigner>,
    _blobs: tempfile::TempDir,
}

fn file(path: &str, value: &Value) -> (String, Vec<u8>) {
    (path.to_owned(), value.to_string().into_bytes())
}

/// `ug.moh.anc@1.0.0`, declaring worklist columns (presentation) and tracing after a missed
/// visit in 14–28 days (clinically visible).
fn anc() -> Files {
    Files::from([
        file(
            "package.json",
            &json!({
                "name": "ug.moh.anc", "version": "1.0.0", "fhirVersions": ["5.0.0"],
                "kind": "program", "platform": { "minSoftware": "0.1.0", "formatVersion": 1 }
            }),
        ),
        file(
            "Library-manifest.json",
            &json!({
                "resourceType": "Library", "id": "manifest",
                "url": "https://health.go.ug/fhir/Library/ug.moh.anc-manifest",
                "version": "1.0.0", "status": "active", "type": { "text": "asset-collection" }
            }),
        ),
        file(
            "configuration/override-points.json",
            &json!({
                "$schema": OVERRIDE_POINTS_SCHEMA,
                "points": [
                    {
                        "key": "worklist.columns", "type": "order",
                        "default": ["name", "age", "waiting"],
                        "allowed": { "values": ["name", "age", "waiting"] },
                        "class": "presentation"
                    },
                    {
                        "key": "tracing.missed-visit-days", "type": "integer", "default": 14,
                        "allowed": { "minimum": 14, "maximum": 28 },
                        "class": "clinically-visible"
                    }
                ]
            }),
        ),
    ])
}

async fn central() -> Central {
    let connection = Connection::open(&Settings {
        target: Target::Memory,
        namespace: "central".into(),
        database: "settings".into(),
    })
    .await
    .expect("open");
    migrate(&connection, MIGRATIONS).await.expect("migrate");
    let clock = Arc::new(SystemClock);
    let store = SurrealStore::new(connection, clock.clone());
    let areas = AdministrativeAreas {
        national: Some("Ministry of Health".into()),
        regions: vec![Area {
            code: "region-central".into(),
            name: "Central".into(),
        }],
        districts: ["kampala", "wakiso"]
            .map(|d| District {
                code: format!("district-{d}"),
                name: d.into(),
                region: "region-central".into(),
            })
            .to_vec(),
    };
    let rows = parse_nhfr_csv(
        "nhfr_id,name,district,status,latitude,longitude\n\
         KAM013,Kisenyi HC IV,district-kampala,open,,\n\
         WAK001,Wakiso HC IV,district-wakiso,open,,\n",
    )
    .expect("rows");
    let plan = plan_import(&Places::default(), &areas, &rows).expect("plan");
    health_registries_app::places::apply_import(&store, &NoAudit, "test", &plan)
        .await
        .expect("import");

    let now = health_time::Timestamp::now();
    let root = Authority::root("Uganda Health Root", now).expect("root");
    let key = new_key().expect("key");
    let issued = root
        .issue_publication(
            &request(&key, "MoH publication signing").expect("request"),
            "MoH publication signing",
            now,
        )
        .expect("publication certificate");
    let signer =
        Arc::new(LocalSigner::from_pem(&key.serialize_pem(), issued.pem()).expect("signer"));
    let dir = tempfile::tempdir().expect("dir");
    let publications = Publications::new(
        store.clone(),
        FsBlobStore::open(dir.path()).expect("blobs"),
        clock,
        Schemas::platform(),
        Arc::new(NoSandbox),
        "central",
    );
    let id = "ug.moh.anc@1.0.0";
    publications.draft(&anc(), "ann").await.expect("draft");
    publications.submit(id, "ann").await.expect("submit");
    publications.review(id, "rita").await.expect("review");
    publications.approve(id, "bob").await.expect("approve");
    publications.approve(id, "cara").await.expect("approve");
    let published = publications
        .publish(id, "ops", signer.as_ref())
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
    Central {
        store,
        publications,
        signer,
        _blobs: dir,
    }
}

fn subject(account: &str, place: &str, area: bool, permissions: &[&str]) -> Subject {
    Subject {
        account: account.into(),
        facility: place.into(),
        permissions: Permissions(permissions.iter().map(|p| (*p).to_owned()).collect()),
        programs: BTreeSet::new(),
        purpose: None,
        break_glass: None,
        area,
    }
}

async fn call(
    central: &Central,
    who: Subject,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let app = router(
        central.store.clone(),
        central.publications.clone(),
        Some(central.signer.clone()),
    )
    .layer(Extension(who));
    let request = HttpRequest::builder().method(method).uri(path);
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .expect("request");
    let response = app.oneshot(request).await.expect("response");
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn admin() -> Subject {
    subject("fay", "KAM013", false, &[OVERRIDE_PERMISSION])
}

fn point<'a>(page: &'a Value, key: &str) -> &'a Value {
    page["points"]
        .as_array()
        .expect("points")
        .iter()
        .find(|p| p["point"]["key"] == key)
        .expect("point")
}

#[tokio::test]
async fn a_facility_admin_with_the_permission_changes_a_presentation_override_and_it_applies() {
    let central = central().await;
    let columns = json!(["waiting", "name", "age"]);
    let change = json!({ "changes": [
        { "package": "ug.moh.anc", "key": "worklist.columns", "value": columns }
    ] });

    // Without configuration.override, the page and the change are refused.
    let clerk = subject("cal", "KAM013", false, &["queues.view"]);
    let (status, _) = call(&central, clerk.clone(), "GET", "/", None).await;
    assert_eq!(status, 403);
    let (status, body) = call(&central, clerk, "POST", "/", Some(change.clone())).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("configuration.override")),
        "{body}"
    );

    let (status, page) = call(&central, admin(), "GET", "/", None).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(
        page["scope"],
        json!({ "level": "facility", "facility": "KAM013" })
    );
    assert_eq!(page["place"]["name"], "Kisenyi HC IV");
    assert_eq!(page["canChange"], true);
    assert_eq!(
        point(&page, "worklist.columns")["point"]["class"],
        "presentation"
    );
    assert_eq!(point(&page, "worklist.columns")["value"], Value::Null);

    // With it, the change is published as KAM013's override and applies at once.
    let (status, body) = call(&central, admin(), "POST", "/", Some(change)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["published"], "ug.facility.kam013@1.0.0");
    assert_eq!(body["request"], Value::Null);
    assert_eq!(point(&body["page"], "worklist.columns")["value"], columns);
    let activations = central
        .publications
        .activations()
        .await
        .expect("activations");
    assert!(activations.iter().any(|a| {
        a.activation.package == "ug.facility.kam013"
            && a.activation.scope
                == Scope::Facility {
                    facility: "KAM013".into(),
                }
    }));

    // A value the point does not allow is refused.
    let (status, body) = call(
        &central,
        admin(),
        "POST",
        "/",
        Some(json!({ "changes": [
            { "package": "ug.moh.anc", "key": "worklist.columns", "value": ["name"] }
        ] })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
}

#[tokio::test]
async fn a_clinically_visible_override_stays_pending_until_approved() {
    let central = central().await;
    let (status, body) = call(
        &central,
        admin(),
        "POST",
        "/",
        Some(json!({ "changes": [
            { "package": "ug.moh.anc", "key": "tracing.missed-visit-days", "value": 21 }
        ] })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["published"], Value::Null);
    assert_eq!(body["request"]["status"], "pending");
    let id = body["request"]["id"].as_str().expect("id").to_owned();
    assert_eq!(
        point(&body["page"], "tracing.missed-visit-days")["value"],
        Value::Null
    );
    assert_eq!(body["page"]["pending"][0]["id"], id.as_str());

    // A facility session with the review permissions is no district or central reviewer; nor
    // is Wakiso's reviewer, whose area KAM013 is not in.
    let review = ["metadata.review", "metadata.approve"];
    let at_facility = subject("rita", "KAM013", false, &review);
    let (status, _) = call(&central, at_facility, "GET", "/requests", None).await;
    assert_eq!(status, 403);
    let wakiso = subject("wanda", "district-wakiso", true, &review);
    let (status, listed) = call(&central, wakiso.clone(), "GET", "/requests", None).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["requests"], json!([]));
    let path = format!("/requests/{id}/approve");
    let (status, _) = call(&central, wakiso, "POST", &path, None).await;
    assert_eq!(status, 403);

    // Kampala's reviewer sees it and approves it: then it applies.
    let kampala = subject("rita", "district-kampala", true, &review);
    let (status, listed) = call(&central, kampala.clone(), "GET", "/requests", None).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["requests"][0]["id"], id.as_str());
    assert_eq!(listed["requests"][0]["placeName"], "Kisenyi HC IV");
    let (status, approved) = call(&central, kampala, "POST", &path, None).await;
    assert_eq!(status, 200, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["published"], "ug.facility.kam013@1.0.0");
    let (_, page) = call(&central, admin(), "GET", "/", None).await;
    assert_eq!(point(&page, "tracing.missed-visit-days")["value"], 21);
    assert_eq!(page["pending"], json!([]));
}
