//! Which Owner each table and record belongs to (resource-ownership.md, ADR 0004).
//!
//! Every resource type has one head table, a default Owner and optional category partitions.
//! Rule 2 of the ownership matrix splits some types by category: a laboratory Observation
//! belongs to laboratory, an imaging one to imaging, and every other one to clinical-data.

mod generated;

use serde_json::Value;

/// A category coding that moves matching records to another Owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// The coding system.
    pub system: &'static str,
    /// The code.
    pub code: &'static str,
    /// The Owner of records carrying this category.
    pub owner: &'static str,
}

/// The ownership of one resource type and its tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceOwnership {
    /// The FHIR resource type.
    pub resource_type: &'static str,
    /// Its head table; the history table is `{table}_history`.
    pub table: &'static str,
    /// The Owner of records no partition matches.
    pub owner: &'static str,
    /// Category partitions, disjoint by `system|code`.
    pub partitions: &'static [Partition],
}

/// The platform category of a FHIR `Device` (ADR 0064): `equipment`, owned by the equipment
/// module, or `patient-assigned`, owned by clinical-data.
pub const DEVICE_CATEGORY: &str = "urn:health:device-category";

/// The Owner of a Provenance: its target's (resource-ownership.md rule 7). Each Provenance row
/// carries the actual Owner in its `owner` column ([`provenance_owner`]).
pub const TARGET_OWNER: &str = "target";

/// The Owner of the unit of work's own tables.
pub const UNIT_OF_WORK: &str = "unit-of-work";

/// Infrastructure tables, written only through the unit of work (persistence.md). The search
/// index tables hold entries derived from each Owner's records, written in that Owner's
/// transaction; no module writes them directly.
pub const INFRASTRUCTURE_TABLES: &[&str] = &[
    "_migration",
    "guard",
    "counter",
    "outbox",
    "sync_state",
    "change_log",
    "sync_upstream",
    "sync_outbox",
    "sync_receipt",
    "sync_conflict",
    "sync_checkpoint",
    "sync_item_state",
    "sync_peer",
    "sync_quarantine",
    "sync_horizon",
    "sync_blob_queue",
    "sync_blob_fetch",
    "blob_owner",
    "sync_grant_outbox",
    "sync_transfer_outbox",
    "sync_transfer_state",
    "ledger_claim",
    "authority_lease",
    "workflow_candidate",
    "patient_facility",
    "idx_token",
    "idx_string",
    "idx_date",
    "idx_reference",
    "idx_quantity",
    "idx_number",
    "idx_uri",
    "idx_composite",
    "idx_missing",
    "reindex_job",
    "condition_lock",
    "idx_ref_in",
    "idx_block",
    "block_count",
];

/// Tables a module owns that hold no FHIR resources: `(table, owner)`.
pub const MODULE_TABLES: &[(&str, &str)] = &[
    // The Inbound Dead Letter and quarantine queue (ADR 0051).
    ("inbound", "integration"),
    // The client registry's review queue.
    ("registry_review", "client-registry"),
    // The authorization server's state (health-auth).
    ("auth_account", "identity"),
    ("auth_code", "identity"),
    ("auth_session", "identity"),
    ("auth_retired_refresh", "identity"),
    ("auth_jti", "identity"),
    ("auth_snapshot", "identity"),
    ("auth_clock_floor", "identity"),
    ("auth_phone_account", "identity"),
    ("auth_otp", "identity"),
    ("auth_device", "identity"),
    ("auth_enrollment", "identity"),
    ("auth_pin", "identity"),
    ("auth_local_grant", "identity"),
    ("auth_local_revocation", "identity"),
    ("auth_local_config", "identity"),
    ("auth_local_provisional", "identity"),
    ("node_provisioning_code", "identity"),
    ("node", "identity"),
    ("node_recovery_key", "identity"),
    ("node_revocations", "identity"),
    ("package_lifecycle", "configuration"),
    ("package_lifecycle_record", "configuration"),
    ("published_package", "configuration"),
    ("package_activation", "configuration"),
    ("package_staged", "configuration"),
    ("package_state", "configuration"),
    ("package_activation_report", "configuration"),
    ("node_activation_report", "configuration"),
    // The DHIS2 instance's metadata Report mappings are checked against (#560).
    ("dhis2_metadata", "configuration"),
    // Each facility's HMIS org unit ID and forms reported through the platform (#560).
    ("facility_reporting", "configuration"),
    // Facility settings' clinically visible changes waiting for a reviewer (#833).
    ("override_request", "configuration"),
    // Staged software roll-out (#136).
    ("platform_release", "configuration"),
    ("release_rollout", "configuration"),
    ("workflow_instance", "workflow"),
    ("workflow_history", "workflow"),
    ("workflow_timer", "workflow"),
    ("workflow_inbox", "workflow"),
    ("workflow_task", "workflow"),
    ("caregiver_grant", "consent"),
    ("stock_transfer", "inventory"),
    ("stock_reconciliation", "inventory"),
    ("transfer_match", "inventory"),
    ("stock_count", "inventory"),
    ("stock_goods_received", "inventory"),
    ("stock_requisition", "inventory"),
    ("stock_reservation", "inventory"),
    ("coverage_accumulator", "coverage"),
    ("coverage_eligibility", "coverage"),
    ("ledger_posting", "financial-ledger"),
    ("charge", "billing"),
    ("encounter_state", "encounters"),
    ("queue_entry", "patient-flow"),
    ("lab_test", "laboratory"),
    ("billing_deferral", "billing"),
    ("billing_settlement", "billing"),
    ("billing_waiver", "billing"),
    ("payment", "payments"),
    ("price_book", "pricing"),
    ("price_rule", "pricing"),
    ("cash_shift", "payments"),
    ("payment_exception", "payments"),
    ("provider_request", "payments"),
    ("break_glass", "identity"),
    // Indicators computed on the node (#554).
    ("indicator_member", "analytics"),
    ("indicator_summary", "analytics"),
    ("indicator_state", "analytics"),
    // Summaries synced to central, and kept there per facility (#555).
    ("indicator_summary_upstream", "analytics"),
    ("facility_indicator_summary", "analytics"),
    ("facility_indicator_sync", "analytics"),
    // Saved Visualizations and Dashboards, user content at central (#602).
    ("saved_visualization", "analytics"),
    ("saved_dashboard", "analytics"),
    // Stock (health-inventory).
    ("stock_balance", "inventory"),
    ("stock_movement", "inventory"),
];

/// Every owned resource type, sorted by type.
pub fn resources() -> &'static [ResourceOwnership] {
    generated::RESOURCES
}

/// The ownership entry for a resource type, if the platform stores it.
pub fn resource(resource_type: &str) -> Option<&'static ResourceOwnership> {
    generated::RESOURCES
        .iter()
        .find(|r| r.resource_type == resource_type)
}

/// The target of a Provenance: the type and id of its first `target` reference
/// (`Type/id` or `Type/id/_history/version`).
pub fn provenance_target(record: &Value) -> Option<(&str, &str)> {
    let reference = record["target"].as_array()?.first()?["reference"].as_str()?;
    let mut parts = reference.split('/');
    Some((parts.next()?, parts.next()?))
}

/// The Owner of a Provenance whose target is `target` (`target_type` stored as `target_record`).
pub fn provenance_owner(target_type: &str, target_record: &Value) -> Option<&'static str> {
    if target_type == "Provenance" {
        return None;
    }
    owner_of(target_type, target_record)
}

/// The Owner of one record: the first partition whose category coding it carries, otherwise
/// the type's default Owner. `None` for a type the platform does not store.
pub fn owner_of(resource_type: &str, record: &Value) -> Option<&'static str> {
    let entry = resource(resource_type)?;
    let codings = record
        .get("category")
        .into_iter()
        .flat_map(|c| {
            c.as_array()
                .map_or_else(|| std::slice::from_ref(c), Vec::as_slice)
        })
        .filter_map(|concept| concept.get("coding")?.as_array())
        .flatten();
    for coding in codings {
        let (system, code) = (
            coding.get("system").and_then(Value::as_str),
            coding.get("code").and_then(Value::as_str),
        );
        if let Some(p) = entry
            .partitions
            .iter()
            .find(|p| Some(p.system) == system && Some(p.code) == code)
        {
            return Some(p.owner);
        }
    }
    Some(entry.owner)
}
