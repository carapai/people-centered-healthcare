//! The Facility settings page's API at central (ADR 0067; configuration.md § Overrides; #833),
//! under `/api/facility-settings/`, acting as the signed-in account. Not part of the Studio, and
//! central only: an offline facility waits, and its edge receives the published override
//! through configuration sync.
//!
//! - `GET /` answers the session's scope: its facility, or its district for a district session.
//!   Each override point the base packages active there declare, the scope's value, what it
//!   inherits from its district, what a newer base no longer allows, its settings whose point is
//!   gone, and its pending requests (`health_publication::settings`). It needs
//!   [`OVERRIDE_PERMISSION`] or the reviewer's permissions; `canChange` says whether the session
//!   may change them, `canReview` whether it reviews requests.
//! - `POST /` changes them (`{"changes": [{"package", "key", "value"}]}`, a `null` value going
//!   back to what the scope inherits). It needs [`OVERRIDE_PERMISSION`], held at the facility or
//!   the district whose layer it changes: nobody changes a layer above their own scope.
//!   Presentation and operational changes are published as the scope's next override version and
//!   activated there at once, with the admin as their approver; clinically visible ones become a
//!   pending request. A point the active bases do not declare, or a value it does not allow, is
//!   refused (422) and nothing changes.
//! - `GET /requests` lists the pending requests in the session's area, and
//!   `POST /requests/{id}/approve` and `POST /requests/{id}/reject` (`{"reason": "…"}`) decide
//!   one. They need `metadata.review` and `metadata.approve` held at a district or central, for
//!   a scope in that area; whoever asked may not decide.
//!
//! Applying and approving sign with central's publication-signing key: without it they answer
//! 503.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use health_access_policy::Subject;
use health_configuration::activation::{Chain, Scope};
use health_configuration::overrides::{Request, SettingChange};
use health_facility_registry::{PlaceLevel, Places};
use health_persistence::Store as _;
use health_publication::{Error, LocalSigner, Publications};
use health_registries_app::places::places;
use health_surrealdb::SurrealStore;
use serde::Deserialize;
use serde_json::{Value, json};

/// The use-case permission that changes a facility's or district's override points (ADR 0067).
pub(crate) const OVERRIDE_PERMISSION: &str = "configuration.override";
/// What a reviewer of clinically visible requests holds, both of them (ADR 0067).
const REVIEW_PERMISSIONS: [&str; 2] = ["metadata.review", "metadata.approve"];

#[derive(Clone)]
struct SettingsApi {
    store: SurrealStore,
    publications: Publications,
    signer: Option<Arc<LocalSigner>>,
}

/// The routes over `publications`, publishing with `signer` when central has the
/// publication-signing key, and reading places from `store`. They expect the subject layer's
/// `Subject`.
pub(crate) fn router(
    store: SurrealStore,
    publications: Publications,
    signer: Option<Arc<LocalSigner>>,
) -> Router {
    Router::new()
        .route("/", get(page).post(change))
        .route("/requests", get(requests))
        .route("/requests/{id}/{decision}", post(decide))
        .with_state(SettingsApi {
            store,
            publications,
            signer,
        })
}

fn problem(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

fn failure(error: &Error) -> Response {
    match error {
        Error::NotFound(detail) => problem(StatusCode::NOT_FOUND, detail.clone()),
        Error::Refused(refused) => problem(StatusCode::CONFLICT, refused.to_string()),
        Error::Conflict(detail) => problem(StatusCode::CONFLICT, detail.clone()),
        Error::Invalid(detail) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail.clone()),
        Error::Package(error) => problem(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
        Error::Stale { .. } => problem(StatusCode::CONFLICT, error.to_string()),
        Error::Store(_) => {
            tracing::error!(error.kind = "store", "facility settings request failed");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the package store failed",
            )
        }
    }
}

fn signed_in(subject: Option<Extension<Subject>>) -> Result<Subject, Box<Response>> {
    subject
        .map(|Extension(s)| s)
        .ok_or_else(|| Box::new(problem(StatusCode::UNAUTHORIZED, "sign in first")))
}

async fn registry(store: &SurrealStore) -> Result<Places, Box<Response>> {
    let unavailable = |error: String| {
        tracing::warn!(%error, "the facility registry is unavailable");
        Box::new(problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "the facility registry is unavailable",
        ))
    };
    let mut tx = store
        .begin()
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    places(&mut tx)
        .await
        .map_err(|e| unavailable(e.to_string()))
}

/// The chain of `scope`: a facility's district is its parent in the registry.
fn chain_of(scope: &Scope, registry: &Places) -> Chain {
    match scope {
        Scope::Facility { facility } => Chain {
            district: registry
                .get(facility)
                .and_then(|p| p.parent.clone())
                .filter(|parent| registry.level_of(parent) == PlaceLevel::District),
            facility: Some(facility.clone()),
            programs: Default::default(),
        },
        Scope::District { district } => Chain {
            district: Some(district.clone()),
            facility: None,
            programs: Default::default(),
        },
        Scope::National | Scope::Program { .. } => Chain::default(),
    }
}

/// The layer the session's settings are: its facility, or its district. A region or the
/// national place has none: the national layer is the base package itself.
fn scope_of(subject: &Subject, registry: &Places) -> Result<Scope, Box<Response>> {
    let code = subject.facility.clone();
    match (subject.area, registry.level_of(&code)) {
        (false, _) => Ok(Scope::Facility { facility: code }),
        (true, PlaceLevel::District) => Ok(Scope::District { district: code }),
        (true, _) => Err(Box::new(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "settings are set at a facility or a district; sign in at one",
        ))),
    }
}

/// The place a scope's settings belong to.
fn place_of(scope: &Scope) -> Option<&str> {
    match scope {
        Scope::Facility { facility } | Scope::Program { facility, .. } => Some(facility),
        Scope::District { district } => Some(district),
        Scope::National => None,
    }
}

fn reviews(subject: &Subject) -> bool {
    subject.area
        && REVIEW_PERMISSIONS
            .iter()
            .all(|p| subject.permissions.has(p))
}

/// What the page shows of `scope`, for `subject`.
async fn view(
    api: &SettingsApi,
    subject: &Subject,
    scope: &Scope,
    registry: &Places,
) -> Result<Value, Box<Response>> {
    let settings = api
        .publications
        .scope_settings(scope, &chain_of(scope, registry))
        .await
        .map_err(|e| Box::new(failure(&e)))?;
    let place = place_of(scope).and_then(|code| registry.get(code));
    let mut body = serde_json::to_value(&settings)
        .map_err(|_| Box::new(failure(&Error::Store("json".into()))))?;
    body["place"] = json!({
        "code": place_of(scope),
        "name": place.map(|p| p.name.clone()),
    });
    body["canChange"] = json!(subject.permissions.has(OVERRIDE_PERMISSION));
    body["canReview"] = json!(reviews(subject));
    Ok(body)
}

/// `GET /`.
async fn page(State(api): State<SettingsApi>, subject: Option<Extension<Subject>>) -> Response {
    let subject = match signed_in(subject) {
        Ok(subject) => subject,
        Err(response) => return *response,
    };
    if !subject.permissions.has(OVERRIDE_PERMISSION) && !reviews(&subject) {
        return problem(
            StatusCode::FORBIDDEN,
            format!("the Facility settings page needs the {OVERRIDE_PERMISSION} permission"),
        );
    }
    let registry = match registry(&api.store).await {
        Ok(registry) => registry,
        Err(response) => return *response,
    };
    let scope = match scope_of(&subject, &registry) {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    match view(&api, &subject, &scope, &registry).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => *response,
    }
}

#[derive(Deserialize)]
struct Changes {
    changes: Vec<SettingChange>,
}

/// `POST /`.
async fn change(
    State(api): State<SettingsApi>,
    subject: Option<Extension<Subject>>,
    body: axum::body::Bytes,
) -> Response {
    let subject = match signed_in(subject) {
        Ok(subject) => subject,
        Err(response) => return *response,
    };
    if !subject.permissions.has(OVERRIDE_PERMISSION) {
        return problem(
            StatusCode::FORBIDDEN,
            format!("changing facility settings needs the {OVERRIDE_PERMISSION} permission"),
        );
    }
    let Ok(Changes { changes }) = serde_json::from_slice::<Changes>(&body) else {
        return problem(
            StatusCode::BAD_REQUEST,
            "the body is not {\"changes\": [{\"package\", \"key\", \"value\"}]}",
        );
    };
    let registry = match registry(&api.store).await {
        Ok(registry) => registry,
        Err(response) => return *response,
    };
    let scope = match scope_of(&subject, &registry) {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    let Some(signer) = &api.signer else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "central has no publication-signing key: settings cannot be published",
        );
    };
    let applied = match api
        .publications
        .change_settings(
            &scope,
            &chain_of(&scope, &registry),
            &changes,
            &subject.account,
            signer.as_ref(),
        )
        .await
    {
        Ok(applied) => applied,
        Err(error) => return failure(&error),
    };
    match view(&api, &subject, &scope, &registry).await {
        Ok(page) => Json(json!({
            "published": applied.published.map(|p| p.id),
            "request": applied.request,
            "page": page,
        }))
        .into_response(),
        Err(response) => *response,
    }
}

/// The reviewer, if `subject` holds both review permissions at an area.
fn reviewer(subject: Option<Extension<Subject>>) -> Result<Subject, Box<Response>> {
    let subject = signed_in(subject)?;
    if !reviews(&subject) {
        return Err(Box::new(problem(
            StatusCode::FORBIDDEN,
            "reviewing facility settings needs metadata.review and metadata.approve at a district or central",
        )));
    }
    Ok(subject)
}

fn in_area(request: &Request, subject: &Subject, registry: &Places) -> bool {
    place_of(&request.scope).is_some_and(|code| registry.within(code, &subject.facility))
}

/// `GET /requests`.
async fn requests(State(api): State<SettingsApi>, subject: Option<Extension<Subject>>) -> Response {
    let subject = match reviewer(subject) {
        Ok(subject) => subject,
        Err(response) => return *response,
    };
    let registry = match registry(&api.store).await {
        Ok(registry) => registry,
        Err(response) => return *response,
    };
    match api.publications.pending_override_requests().await {
        Ok(pending) => {
            let listed: Vec<Value> = pending
                .into_iter()
                .filter(|request| in_area(request, &subject, &registry))
                .map(|request| {
                    let name = place_of(&request.scope)
                        .and_then(|code| registry.get(code))
                        .map(|p| p.name.clone());
                    let mut row = serde_json::to_value(&request).unwrap_or(Value::Null);
                    row["placeName"] = json!(name);
                    row
                })
                .collect();
            Json(json!({ "requests": listed })).into_response()
        }
        Err(error) => failure(&error),
    }
}

#[derive(Deserialize, Default)]
struct Decision {
    #[serde(default)]
    reason: String,
}

/// `POST /requests/{id}/approve` and `/reject`.
async fn decide(
    State(api): State<SettingsApi>,
    subject: Option<Extension<Subject>>,
    Path((id, decision)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    let subject = match reviewer(subject) {
        Ok(subject) => subject,
        Err(response) => return *response,
    };
    let registry = match registry(&api.store).await {
        Ok(registry) => registry,
        Err(response) => return *response,
    };
    let request = match api.publications.override_request(&id).await {
        Ok(request) => request,
        Err(error) => return failure(&error),
    };
    if !in_area(&request, &subject, &registry) {
        return problem(
            StatusCode::FORBIDDEN,
            format!("{} is not in your area", request.scope),
        );
    }
    let decided = match decision.as_str() {
        "approve" => {
            let Some(signer) = &api.signer else {
                return problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "central has no publication-signing key: settings cannot be published",
                );
            };
            api.publications
                .approve_override_request(
                    &id,
                    &chain_of(&request.scope, &registry),
                    &subject.account,
                    signer.as_ref(),
                )
                .await
        }
        "reject" => {
            let Decision { reason } = if body.is_empty() {
                Decision::default()
            } else {
                match serde_json::from_slice(&body) {
                    Ok(decision) => decision,
                    Err(_) => {
                        return problem(StatusCode::BAD_REQUEST, "the body is not {\"reason\": …}");
                    }
                }
            };
            api.publications
                .reject_override_request(&id, &subject.account, &reason)
                .await
        }
        _ => {
            return problem(StatusCode::NOT_FOUND, "a request is approved or rejected");
        }
    };
    match decided {
        Ok(request) => Json(request).into_response(),
        Err(error) => failure(&error),
    }
}

#[cfg(test)]
mod tests;
