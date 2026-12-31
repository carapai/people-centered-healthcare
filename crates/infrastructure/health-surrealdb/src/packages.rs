//! Central's publication lifecycle (migration `0027_package_lifecycle`; #88), used by
//! `health-publication`: each lifecycle, its records and each published package as JSON, with
//! the columns lookups need. Tarballs are blobs, outside the database.
//!
//! Central's recorded copy of the DHIS2 instance's metadata (migration `0065_dhis2_metadata`;
//! #560) is kept here too: what Validation checks a Report's DHIS2 mappings against.
//!
//! Facility settings' pending requests (migration `0067_override_requests`; #833; ADR 0067) are
//! kept here too, at central only: each as JSON, with its scope and status.
//!
//! Package activation records (migration `0049_package_activation`; #89) are kept here too: on
//! central, where publication issues them, and on every node they reach by sync.

use health_persistence::{StoreError, WriteError};

use crate::store::SurrealTx;

fn first(rows: Vec<Vec<String>>) -> Option<String> {
    rows.into_iter().next().and_then(|r| r.into_iter().next())
}

fn all(rows: Vec<Vec<String>>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|r| r.into_iter().next())
        .collect()
}

impl SurrealTx {
    /// Creates lifecycle `id` (`name@version`) of `package`, at `stage`, at revision 0. Fails if
    /// it exists.
    pub async fn create_package_lifecycle(
        &mut self,
        id: &str,
        package: &str,
        stage: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "CREATE type::record('package_lifecycle', $id) CONTENT { data: $data, \
             package: $package, stage: $stage, revision: 0 } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("data", data.to_owned()),
                ("package", package.to_owned()),
                ("stage", stage.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// Replaces lifecycle `id` if it is still at revision `before`, taking the next. False if
    /// another change came first.
    pub async fn update_package_lifecycle(
        &mut self,
        id: &str,
        stage: &str,
        data: &str,
        before: u64,
    ) -> Result<bool, WriteError> {
        let updated = self
            .run(
                "UPDATE type::record('package_lifecycle', $id) SET data = $data, stage = $stage, \
                 revision = <int>$before + 1 WHERE revision = <int>$before \
                 RETURN VALUE record::id(id)",
                vec![
                    ("id", id.to_owned()),
                    ("data", data.to_owned()),
                    ("stage", stage.to_owned()),
                    ("before", before.to_string()),
                ],
            )
            .await?;
        Ok(!updated.is_empty())
    }

    /// Moves lifecycle `old` to `new` (a draft that took another version, or one withdrawn), if `old` is still at
    /// revision `before`: `new` is created at the next revision with `data`, `old`'s records
    /// follow it, and `old` is gone. False if another change came first.
    pub async fn rekey_package_lifecycle(
        &mut self,
        old: &str,
        new: &str,
        package: &str,
        stage: &str,
        data: &str,
        before: u64,
    ) -> Result<bool, WriteError> {
        if !self
            .update_package_lifecycle(old, stage, data, before)
            .await?
        {
            return Ok(false);
        }
        self.run(
            "CREATE type::record('package_lifecycle', $id) CONTENT { data: $data, \
             package: $package, stage: $stage, revision: <int>$before + 1 } \
             RETURN VALUE record::id(id)",
            vec![
                ("id", new.to_owned()),
                ("data", data.to_owned()),
                ("package", package.to_owned()),
                ("stage", stage.to_owned()),
                ("before", before.to_string()),
            ],
        )
        .await?;
        self.run(
            "UPDATE package_lifecycle_record SET lifecycle = $new WHERE lifecycle = $old \
             RETURN VALUE record::id(id)",
            vec![("old", old.to_owned()), ("new", new.to_owned())],
        )
        .await?;
        self.run(
            "DELETE type::record('package_lifecycle', $id) RETURN NONE",
            vec![("id", old.to_owned())],
        )
        .await?;
        Ok(true)
    }

    /// The JSON of lifecycle `id` and its revision, if any.
    pub async fn package_lifecycle(
        &mut self,
        id: &str,
    ) -> Result<Option<(String, u64)>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data, <string>revision] FROM type::record('package_lifecycle', $id)",
                vec![("id", id.to_owned())],
            )
            .await?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| match row.as_slice() {
                [data, revision] => Some((data.clone(), revision.parse().ok()?)),
                _ => None,
            }))
    }

    /// The JSON of every lifecycle not yet published nor withdrawn, by id.
    pub async fn open_package_lifecycles(&mut self) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM package_lifecycle \
                 WHERE stage NOT IN ['published', 'withdrawn'] ORDER BY id",
                Vec::new(),
            )
            .await?;
        Ok(all(rows))
    }

    /// The JSON of every lifecycle, published ones too, by id (the Studio's package list).
    pub async fn package_lifecycles(&mut self) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM package_lifecycle ORDER BY id",
                Vec::new(),
            )
            .await?;
        Ok(all(rows))
    }

    /// Appends record `id` (a UUIDv7) to lifecycle `lifecycle`.
    pub async fn append_package_lifecycle_record(
        &mut self,
        id: &str,
        lifecycle: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "CREATE type::record('package_lifecycle_record', $id) CONTENT { data: $data, \
             lifecycle: $lifecycle } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("data", data.to_owned()),
                ("lifecycle", lifecycle.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The JSON of lifecycle `lifecycle`'s records, oldest first.
    pub async fn package_lifecycle_records(
        &mut self,
        lifecycle: &str,
    ) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM package_lifecycle_record WHERE lifecycle = $lifecycle \
                 ORDER BY id",
                vec![("lifecycle", lifecycle.to_owned())],
            )
            .await?;
        Ok(all(rows))
    }

    /// Records published package `id` (`name@version`) of `package`. A second publication of
    /// the same id fails.
    pub async fn create_published_package(
        &mut self,
        id: &str,
        package: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "CREATE type::record('published_package', $id) CONTENT { data: $data, \
             package: $package } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("data", data.to_owned()),
                ("package", package.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The JSON of published package `id`, if any.
    pub async fn published_package(&mut self, id: &str) -> Result<Option<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM type::record('published_package', $id)",
                vec![("id", id.to_owned())],
            )
            .await?;
        Ok(first(rows))
    }

    /// Keeps activation record `id` of `package`, issued at `issued_at` (RFC 3339), and logs it
    /// for the nodes below, unless it is here already: records are never changed. `true` when
    /// it is new.
    pub async fn put_package_activation(
        &mut self,
        id: &str,
        package: &str,
        issued_at: &str,
        data: &str,
    ) -> Result<bool, WriteError> {
        let held = self
            .rows(
                "SELECT VALUE [<string>record::id(id)] FROM type::record('package_activation', $id)",
                vec![("id", id.to_owned())],
            )
            .await
            .map_err(WriteError::Store)?;
        if !held.is_empty() {
            return Ok(false);
        }
        self.run(
            "CREATE type::record('package_activation', $id) CONTENT { package: $package, \
             issued_at: <datetime>$issued_at, data: $data } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("package", package.to_owned()),
                ("issued_at", issued_at.to_owned()),
                ("data", data.to_owned()),
            ],
        )
        .await?;
        self.log_op(crate::sync::ACTIVATIONS, id, data);
        Ok(true)
    }

    /// The JSON of every activation record held here, oldest issued first.
    pub async fn package_activations(&mut self) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM package_activation ORDER BY issued_at, id",
                vec![],
            )
            .await?;
        Ok(all(rows))
    }

    /// Records package `id` (`name@version`) as staged on this node: verified, its tarball
    /// (`digest`) in the blob store, `data` its `package.json`.
    pub async fn put_staged_package(
        &mut self,
        id: &str,
        digest: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "UPSERT type::record('package_staged', $id) CONTENT { digest: $digest, \
             staged_at: time::now(), data: $data } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("digest", digest.to_owned()),
                ("data", data.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The `package.json` of every package staged on this node, by id.
    pub async fn staged_packages(&mut self) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM package_staged ORDER BY id",
                vec![],
            )
            .await?;
        Ok(all(rows))
    }

    /// The tarball sha-256 of staged package `id` (`name@version`), if it is staged.
    pub async fn staged_digest(&mut self, id: &str) -> Result<Option<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [digest] FROM type::record('package_staged', $id)",
                vec![("id", id.to_owned())],
            )
            .await?;
        Ok(first(rows))
    }

    /// The node's active set, as JSON, once it has switched to one.
    pub async fn active_packages(&mut self) -> Result<Option<String>, StoreError> {
        let rows = self
            .rows("SELECT VALUE [data] FROM package_state:node", vec![])
            .await?;
        Ok(first(rows))
    }

    /// Switches the node's active set to `data`, in this transaction: whole, or not at all.
    pub async fn set_active_packages(&mut self, data: &str) -> Result<(), WriteError> {
        self.run(
            "UPSERT package_state:node CONTENT { data: $data, switched_at: time::now() } \
             RETURN VALUE record::id(id)",
            vec![("data", data.to_owned())],
        )
        .await?;
        Ok(())
    }

    /// Keeps a report of a switch, or of an activation that failed (`outcome`).
    pub async fn append_activation_report(
        &mut self,
        id: &str,
        at: &str,
        outcome: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "CREATE type::record('package_activation_report', $id) CONTENT { \
             at: <datetime>$at, outcome: $outcome, data: $data } RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("at", at.to_owned()),
                ("outcome", outcome.to_owned()),
                ("data", data.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The latest `limit` activation reports, newest first.
    pub async fn activation_reports(&mut self, limit: usize) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                &format!(
                    "SELECT VALUE [data] FROM package_activation_report \
                     ORDER BY at DESC, id DESC LIMIT {limit}"
                ),
                vec![],
            )
            .await?;
        Ok(all(rows))
    }

    /// Up to `limit` of this node's activation reports central does not have yet, oldest
    /// first: `[id, JSON]`.
    pub async fn unsent_activation_reports(
        &mut self,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let rows = self
            .rows(
                &format!(
                    "SELECT VALUE [<string>record::id(id), data] FROM package_activation_report \
                     WHERE sent = false ORDER BY at, id LIMIT {limit}"
                ),
                vec![],
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| match row.as_slice() {
                [id, data] => Some((id.clone(), data.clone())),
                _ => None,
            })
            .collect())
    }

    /// Marks this node's reports `ids` as received by central.
    pub async fn activation_reports_sent(&mut self, ids: &[String]) -> Result<(), WriteError> {
        for id in ids {
            self.run(
                "UPDATE type::record('package_activation_report', $id) SET sent = true \
                 RETURN VALUE record::id(id)",
                vec![("id", id.clone())],
            )
            .await?;
        }
        Ok(())
    }

    /// Keeps `node`'s activation report `id` (`outcome` at `at`), once.
    pub async fn receive_activation_report(
        &mut self,
        node: &str,
        id: &str,
        at: &str,
        outcome: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "UPSERT type::record('node_activation_report', [$node, $id]) CONTENT { node: $node, \
             at: <datetime>$at, outcome: $outcome, received_at: time::now(), data: $data } \
             RETURN VALUE $id",
            vec![
                ("node", node.to_owned()),
                ("id", id.to_owned()),
                ("at", at.to_owned()),
                ("outcome", outcome.to_owned()),
                ("data", data.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The latest `limit` reports nodes sent, newest first: `[node, JSON]`.
    pub async fn node_activation_reports(
        &mut self,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let rows = self
            .rows(
                &format!(
                    "SELECT VALUE [node, data] FROM node_activation_report \
                     ORDER BY at DESC, id DESC LIMIT {limit}"
                ),
                vec![],
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| match row.as_slice() {
                [node, data] => Some((node.clone(), data.clone())),
                _ => None,
            })
            .collect())
    }

    /// The JSON of every published version of `package`.
    pub async fn published_versions(&mut self, package: &str) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM published_package WHERE package = $package ORDER BY id",
                vec![("package", package.to_owned())],
            )
            .await?;
        Ok(all(rows))
    }

    /// Records `export`, the DHIS2 instance's metadata as it exported it, by `by`, replacing
    /// any copy recorded before (migration `0065_dhis2_metadata`; #560).
    pub async fn put_dhis2_metadata(&mut self, export: &str, by: &str) -> Result<(), WriteError> {
        self.run(
            "UPSERT dhis2_metadata:instance CONTENT { export: $export, recorded_by: $by, \
             recorded_at: time::now() } RETURN NONE",
            vec![("export", export.to_owned()), ("by", by.to_owned())],
        )
        .await?;
        Ok(())
    }

    /// The recorded copy of the DHIS2 instance's metadata, as exported, if one is recorded.
    pub async fn dhis2_metadata(&mut self) -> Result<Option<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [export] FROM dhis2_metadata:instance",
                Vec::new(),
            )
            .await?;
        Ok(first(rows))
    }

    /// Keeps override request `id` (`scope` as text, `status`, asked for at `requested_at`, RFC
    /// 3339) as `data`, replacing what was kept under `id`.
    pub async fn put_override_request(
        &mut self,
        id: &str,
        scope: &str,
        status: &str,
        requested_at: &str,
        data: &str,
    ) -> Result<(), WriteError> {
        self.run(
            "UPSERT type::record('override_request', $id) CONTENT { scope: $scope, \
             status: $status, requested_at: <datetime>$requested_at, data: $data } \
             RETURN VALUE record::id(id)",
            vec![
                ("id", id.to_owned()),
                ("scope", scope.to_owned()),
                ("status", status.to_owned()),
                ("requested_at", requested_at.to_owned()),
                ("data", data.to_owned()),
            ],
        )
        .await?;
        Ok(())
    }

    /// The JSON of override request `id`, if any.
    pub async fn override_request(&mut self, id: &str) -> Result<Option<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM type::record('override_request', $id)",
                vec![("id", id.to_owned())],
            )
            .await?;
        Ok(first(rows))
    }

    /// The JSON of every override request with `status`, oldest asked for first.
    pub async fn override_requests(&mut self, status: &str) -> Result<Vec<String>, StoreError> {
        let rows = self
            .rows(
                "SELECT VALUE [data] FROM override_request WHERE status = $status \
                 ORDER BY requested_at, id",
                vec![("status", status.to_owned())],
            )
            .await?;
        Ok(all(rows))
    }
}
