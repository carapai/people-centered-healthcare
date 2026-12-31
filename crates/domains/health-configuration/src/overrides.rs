//! Override points (ADR 0026, ADR 0067; configuration.md § Overrides): the settings a base
//! package lets a district or facility change, and the override packages that change them.
//!
//! - **Declarations.** A base package declares its points in [`OVERRIDE_POINTS`], each a
//!   [`Point`] with a key, a [`Type`], a default, the values allowed ([`Allowed`]: a list or a
//!   range) and a [`Class`]: presentation, operational or clinically visible. A declaration is
//!   checked by [`point_problems`]: its default must be allowed, and no point may hide a question
//!   ([`PointProblem::Hides`]). A list a scope may reorder is an [`Type::Order`]: its value holds
//!   every allowed value once, so reordering never drops one.
//! - **Override packages.** A package of kind [`PackageKind::Override`], one per scope (e.g.
//!   `ug.facility.kam013`), holds only its settings in [`OVERRIDES`], each naming the base
//!   package and the key it sets ([`Setting`]). It has no dependencies, so it keeps working
//!   across base versions while its values stay allowed, and it never carries profiles,
//!   terminology, mappings, workflows or clinical rules ([`package_problems`]).
//! - **Validation** ([`check`]): a setting whose key the base does not declare is refused
//!   ([`SettingProblem::Undeclared`]), as is a value the point does not allow. Publication checks
//!   an override package against the latest published version of each base it names, and
//!   activation of a base version in a scope is blocked while an override there is orphaned or
//!   outside the new values. Removing or narrowing a point needs a major version of the base
//!   ([`point_changes`], read by the semver check).
//! - **Facility settings** (ADR 0067): a scope's admin asks for [`SettingChange`]s. Those of
//!   presentation and operational points are applied at once ([`apply`] on top of the scope's
//!   settings, published as the next version); clinically visible ones wait in a [`Request`]
//!   until a district or central reviewer approves it ([`split`]). Each scope has one override
//!   package, named by [`package_for`].

use std::collections::BTreeSet;
use std::fmt;

use health_time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::activation::Scope;
use crate::package::{INDEX, MANIFEST, PACKAGE_JSON, PackageKind, valid_name};

/// Where a base package declares its override points, under the package root.
pub const OVERRIDE_POINTS: &str = "configuration/override-points.json";

/// Where an override package holds its settings, under the package root.
pub const OVERRIDES: &str = "configuration/overrides.json";

/// Who may apply a change to a point (ADR 0067).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// Section order and collapsing, widgets and hints, worklist columns: the admin alone.
    Presentation,
    /// Services and service points, queues, clinic days, slot lengths, Financial Gates,
    /// printing: the admin alone.
    Operational,
    /// Programs active here, program-declared ranges: after a district or central reviewer
    /// approves.
    ClinicallyVisible,
}

/// What a point's value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Type {
    /// On or off.
    Boolean,
    /// A whole number, from a list or within a range.
    Integer,
    /// One code from a list.
    Code,
    /// Some codes from a list, each at most once.
    Codes,
    /// Every code of a list, once each, in the order chosen: a reordering that drops nothing.
    Order,
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Code => "code",
            Self::Codes => "codes",
            Self::Order => "order",
        })
    }
}

/// A point's value, a default or a setting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    /// For a [`Type::Boolean`].
    Boolean(bool),
    /// For a [`Type::Integer`].
    Integer(i64),
    /// For a [`Type::Code`].
    Code(String),
    /// For a [`Type::Codes`] or [`Type::Order`].
    Codes(Vec<String>),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boolean(value) => write!(f, "{value}"),
            Self::Integer(value) => write!(f, "{value}"),
            Self::Code(code) => f.write_str(code),
            Self::Codes(codes) => write!(f, "[{}]", codes.join(", ")),
        }
    }
}

/// The values a point allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Allowed {
    /// Whole numbers from `minimum` to `maximum`, both included.
    Range {
        /// The least allowed.
        minimum: i64,
        /// The most allowed.
        maximum: i64,
    },
    /// These values: integers for a [`Type::Integer`], codes otherwise.
    Values {
        /// The values.
        values: Vec<Value>,
    },
}

impl Allowed {
    fn contains(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Range { minimum, maximum }, Value::Integer(n)) => {
                (*minimum..=*maximum).contains(n)
            }
            (Self::Values { values }, _) => values.contains(value),
            _ => false,
        }
    }

    fn code(&self, code: &str) -> bool {
        self.contains(&Value::Code(code.to_owned()))
    }
}

impl fmt::Display for Allowed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range { minimum, maximum } => write!(f, "{minimum} to {maximum}"),
            Self::Values { values } => {
                let shown: Vec<String> = values.iter().map(ToString::to_string).collect();
                write!(f, "one of {}", shown.join(", "))
            }
        }
    }
}

/// One override point a base package declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    /// Its key, e.g. `tracing.missed-visit-days`.
    pub key: String,
    /// What its value is.
    #[serde(rename = "type")]
    pub kind: Type,
    /// Its value where no scope sets one.
    pub default: Value,
    /// The values a scope may choose; none for a [`Type::Boolean`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Allowed>,
    /// Who may apply a change.
    pub class: Class,
    /// What it changes, for the Facility settings page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Why a value is not one a point allows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValueProblem {
    /// Not a value of the point's type.
    #[error("{value} is not a {expected}")]
    WrongType {
        /// The point's type.
        expected: Type,
        /// The value.
        value: Value,
    },
    /// Not among the values, or outside the range, the point allows.
    #[error("{value} is not allowed: {allowed}")]
    NotAllowed {
        /// The value.
        value: Value,
        /// What the point allows.
        allowed: Allowed,
    },
    /// A code chosen twice.
    #[error("{0} is chosen twice")]
    Twice(String),
    /// An order that leaves out allowed codes: it would hide them.
    #[error("the order leaves out {}", .0.join(", "))]
    LeavesOut(Vec<String>),
}

impl Point {
    /// Whether `value` is one this point allows.
    pub fn check(&self, value: &Value) -> Result<(), ValueProblem> {
        let wrong = || ValueProblem::WrongType {
            expected: self.kind,
            value: value.clone(),
        };
        let not_allowed = |value: Value| ValueProblem::NotAllowed {
            value,
            allowed: self
                .allowed
                .clone()
                .unwrap_or(Allowed::Values { values: Vec::new() }),
        };
        match (self.kind, value) {
            (Type::Boolean, Value::Boolean(_)) => Ok(()),
            (Type::Integer, Value::Integer(_)) | (Type::Code, Value::Code(_)) => {
                match &self.allowed {
                    Some(allowed) if allowed.contains(value) => Ok(()),
                    _ => Err(not_allowed(value.clone())),
                }
            }
            (Type::Codes | Type::Order, Value::Codes(codes)) => {
                let Some(allowed) = &self.allowed else {
                    return Err(not_allowed(value.clone()));
                };
                let mut seen = BTreeSet::new();
                for code in codes {
                    if !allowed.code(code) {
                        return Err(not_allowed(Value::Code(code.clone())));
                    }
                    if !seen.insert(code) {
                        return Err(ValueProblem::Twice(code.clone()));
                    }
                }
                if self.kind == Type::Order
                    && let Allowed::Values { values } = allowed
                {
                    let missing: Vec<String> = values
                        .iter()
                        .filter_map(|value| match value {
                            Value::Code(code) if !seen.contains(code) => Some(code.clone()),
                            _ => None,
                        })
                        .collect();
                    if !missing.is_empty() {
                        return Err(ValueProblem::LeavesOut(missing));
                    }
                }
                Ok(())
            }
            _ => Err(wrong()),
        }
    }
}

/// A key: lower-case letters and digits in parts joined by `.` or `-`, e.g.
/// `tracing.missed-visit-days`.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key.split(['.', '-']).all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// The words a key may not use: a point that hid a question would make records incomparable
/// across facilities (ADR 0067). Turning a program's forms off means turning the program off.
const HIDING: &[&str] = &[
    "hidden",
    "hide",
    "hides",
    "visible",
    "visibility",
    "show",
    "shown",
];

/// Why a base package's declarations may not be published.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PointProblem {
    /// Not a key.
    #[error("{0:?} is not an override point key")]
    Key(String),
    /// Two points with one key.
    #[error("the override point {0} is declared twice")]
    Duplicate(String),
    /// A point named for hiding something.
    #[error("the override point {0} would hide a question: a point never hides one")]
    Hides(String),
    /// Allowed values that do not suit the point's type.
    #[error("the override point {key}: {detail}")]
    Allowed {
        /// The point.
        key: String,
        /// Why.
        detail: String,
    },
    /// A default the point does not allow.
    #[error("the override point {key}'s default: {problem}")]
    Default {
        /// The point.
        key: String,
        /// Why.
        problem: ValueProblem,
    },
}

fn allowed_problem(point: &Point) -> Option<String> {
    let codes = |values: &[Value]| {
        values
            .iter()
            .all(|value| matches!(value, Value::Code(code) if !code.is_empty()))
    };
    let integers = |values: &[Value]| {
        values
            .iter()
            .all(|value| matches!(value, Value::Integer(_)))
    };
    match (point.kind, &point.allowed) {
        (Type::Boolean, None) => None,
        (Type::Boolean, Some(_)) => {
            Some("a boolean allows true and false, and lists no values".into())
        }
        (_, None) => Some(format!(
            "a point of type {} must say which values it allows",
            point.kind
        )),
        (Type::Integer, Some(Allowed::Range { minimum, maximum })) => {
            (minimum > maximum).then(|| format!("the range {minimum} to {maximum} is empty"))
        }
        (_, Some(Allowed::Range { .. })) => Some(format!(
            "a point of type {} allows a list of codes, not a range",
            point.kind
        )),
        (kind, Some(Allowed::Values { values })) => {
            let distinct: BTreeSet<&Value> = values.iter().collect();
            if values.is_empty() {
                Some("it allows no values".into())
            } else if distinct.len() != values.len() {
                Some("it lists a value twice".into())
            } else if kind == Type::Integer && !integers(values) {
                Some("an integer allows whole numbers".into())
            } else if kind != Type::Integer && !codes(values) {
                Some(format!("a point of type {kind} allows codes"))
            } else {
                None
            }
        }
    }
}

/// The problems with a base package's declarations; none if they may be published.
pub fn point_problems(points: &[Point]) -> Vec<PointProblem> {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for point in points {
        let key = &point.key;
        if !valid_key(key) {
            problems.push(PointProblem::Key(key.clone()));
        } else if key.split(['.', '-']).any(|word| HIDING.contains(&word)) {
            problems.push(PointProblem::Hides(key.clone()));
        }
        if !seen.insert(key) {
            problems.push(PointProblem::Duplicate(key.clone()));
        }
        if let Some(detail) = allowed_problem(point) {
            problems.push(PointProblem::Allowed {
                key: key.clone(),
                detail,
            });
        } else if let Err(problem) = point.check(&point.default) {
            problems.push(PointProblem::Default {
                key: key.clone(),
                problem,
            });
        }
    }
    problems
}

/// One value an override package sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    /// The base package that declares the point, e.g. `ug.moh.anc`.
    pub package: String,
    /// The point's key.
    pub key: String,
    /// The value chosen.
    pub value: Value,
}

/// Why an override package's settings may not be published or activated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingProblem {
    /// A key the base does not declare: never declared, or removed by a newer base (orphaned).
    #[error("{package} declares no override point {key}")]
    Undeclared {
        /// The base package.
        package: String,
        /// The key.
        key: String,
    },
    /// A value the point does not allow, e.g. outside a range a newer base narrowed.
    #[error("{package} {key}: {problem}")]
    Value {
        /// The base package.
        package: String,
        /// The key.
        key: String,
        /// Why.
        problem: ValueProblem,
    },
    /// One point set twice.
    #[error("{package} {key} is set twice")]
    Duplicate {
        /// The base package.
        package: String,
        /// The key.
        key: String,
    },
}

/// The problems an override package's settings have on their own: a point set twice.
pub fn setting_problems(settings: &[Setting]) -> Vec<SettingProblem> {
    let mut seen = BTreeSet::new();
    settings
        .iter()
        .filter(|setting| !seen.insert((&setting.package, &setting.key)))
        .map(|setting| SettingProblem::Duplicate {
            package: setting.package.clone(),
            key: setting.key.clone(),
        })
        .collect()
}

/// The settings for base package `base` checked against the points it declares: each key must be
/// declared and each value allowed. Settings for other packages are not looked at.
pub fn check(base: &str, points: &[Point], settings: &[Setting]) -> Vec<SettingProblem> {
    settings
        .iter()
        .filter(|setting| setting.package == base)
        .filter_map(|setting| {
            let Some(point) = points.iter().find(|point| point.key == setting.key) else {
                return Some(SettingProblem::Undeclared {
                    package: setting.package.clone(),
                    key: setting.key.clone(),
                });
            };
            point
                .check(&setting.value)
                .err()
                .map(|problem| SettingProblem::Value {
                    package: setting.package.clone(),
                    key: setting.key.clone(),
                    problem,
                })
        })
        .collect()
}

/// The base packages `settings` name, each once.
pub fn bases(settings: &[Setting]) -> BTreeSet<&str> {
    settings
        .iter()
        .map(|setting| setting.package.as_str())
        .collect()
}

/// How a declared point changed from one version of its base package to the next: what the
/// semver check weighs (configuration.md § Overrides). Removing or narrowing a point can break a
/// scope's setting, so it needs a major version; anything else a minor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PointChange {
    /// A new point.
    Added,
    /// A point no longer declared: settings of it are orphaned.
    Removed,
    /// A point that no longer allows every value it allowed: another type, a smaller range or
    /// list, or an order of other codes (a stored order would leave a new code out).
    Narrowed,
    /// A point whose default, class, description or widened values changed.
    Changed,
}

impl fmt::Display for PointChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Narrowed => "narrowed",
            Self::Changed => "changed",
        })
    }
}

impl PointChange {
    /// Whether a scope's setting may stop being valid: a removed or narrowed point.
    pub fn breaks(self) -> bool {
        matches!(self, Self::Removed | Self::Narrowed)
    }
}

/// Whether `after` still allows every value `before` allowed.
fn keeps_values(before: &Point, after: &Point) -> bool {
    if before.kind != after.kind {
        return false;
    }
    let (Some(was), Some(now)) = (&before.allowed, &after.allowed) else {
        // A boolean allows true and false in every version.
        return before.allowed.is_none() && after.allowed.is_none();
    };
    match (before.kind, was, now) {
        (Type::Order, Allowed::Values { values: a }, Allowed::Values { values: b }) => {
            a.iter().collect::<BTreeSet<_>>() == b.iter().collect::<BTreeSet<_>>()
        }
        (
            _,
            Allowed::Range { minimum, maximum },
            Allowed::Range {
                minimum: low,
                maximum: high,
            },
        ) => low <= minimum && high >= maximum,
        (_, Allowed::Range { minimum, maximum }, Allowed::Values { values }) => {
            // Never more numbers to look at than the list holds.
            maximum.saturating_sub(*minimum) < i64::try_from(values.len()).unwrap_or(i64::MAX)
                && (*minimum..=*maximum).all(|n| now.contains(&Value::Integer(n)))
        }
        (_, Allowed::Values { values }, _) => values.iter().all(|value| now.contains(value)),
    }
}

/// How each point changed from `before` to `after`, by key; unchanged points are left out.
pub fn point_changes(before: &[Point], after: &[Point]) -> Vec<(String, PointChange)> {
    let mut changes = Vec::new();
    for point in before {
        match after.iter().find(|p| p.key == point.key) {
            None => changes.push((point.key.clone(), PointChange::Removed)),
            Some(now) if now == point => {}
            Some(now) if !keeps_values(point, now) => {
                changes.push((point.key.clone(), PointChange::Narrowed));
            }
            Some(_) => changes.push((point.key.clone(), PointChange::Changed)),
        }
    }
    for point in after {
        if !before.iter().any(|p| p.key == point.key) {
            changes.push((point.key.clone(), PointChange::Added));
        }
    }
    changes
}

/// Why a package breaks the override rules, whatever its files say.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverrideProblem {
    /// An override package with dependencies.
    #[error(
        "an override package has no dependencies: its settings name the packages they override"
    )]
    Dependencies,
    /// An override package carrying anything but its settings: profiles, terminology, mappings,
    /// workflows and clinical rules are never overridden (ADR 0026).
    #[error("an override package carries only {OVERRIDES}, not {0}")]
    Carries(String),
    /// Settings in a package that is not an override package.
    #[error("only an override package carries {OVERRIDES}")]
    NotAnOverride,
    /// Declarations in an override package or a Language Pack.
    #[error("a {0} package declares no override points")]
    Declares(String),
}

/// The override rules a package of `kind` with these `paths` (under the package root) and
/// dependencies breaks. An override package may hold its `package.json`, manifest and index
/// besides its settings.
pub fn package_problems(
    kind: PackageKind,
    has_dependencies: bool,
    paths: &[String],
) -> Vec<OverrideProblem> {
    let mut problems = Vec::new();
    match kind {
        PackageKind::Override => {
            if has_dependencies {
                problems.push(OverrideProblem::Dependencies);
            }
            for path in paths {
                if ![OVERRIDES, PACKAGE_JSON, MANIFEST, INDEX].contains(&path.as_str()) {
                    problems.push(OverrideProblem::Carries(path.clone()));
                }
            }
        }
        other => {
            if paths.iter().any(|path| path == OVERRIDES) {
                problems.push(OverrideProblem::NotAnOverride);
            }
            if other == PackageKind::Language && paths.iter().any(|path| path == OVERRIDE_POINTS) {
                problems.push(OverrideProblem::Declares("language".into()));
            }
        }
    }
    problems
}

/// One change a scope's admin asks for: a point's new value, or `None` to stop setting it, so
/// the scope takes what it inherits again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingChange {
    /// The base package that declares the point.
    pub package: String,
    /// The point's key.
    pub key: String,
    /// The value chosen; `None` removes the setting.
    #[serde(default)]
    pub value: Option<Value>,
}

/// `settings` with `changes` applied key by key: a value replaces the setting of its point, or
/// adds one; `None` removes it. The other settings stay as they were, in their order.
pub fn apply(settings: &[Setting], changes: &[SettingChange]) -> Vec<Setting> {
    let mut applied = settings.to_vec();
    for change in changes {
        let at = applied
            .iter()
            .position(|s| s.package == change.package && s.key == change.key);
        match (&change.value, at) {
            (Some(value), Some(at)) => applied[at].value = value.clone(),
            (Some(value), None) => applied.push(Setting {
                package: change.package.clone(),
                key: change.key.clone(),
                value: value.clone(),
            }),
            (None, Some(at)) => {
                applied.remove(at);
            }
            (None, None) => {}
        }
    }
    applied
}

/// Whether a change of a point of `class` is applied by the admin alone (presentation,
/// operational) or waits for a reviewer (clinically visible). A point no longer declared
/// (`None`) may only be removed, and its removal is applied at once.
pub fn applies_at_once(class: Option<Class>) -> bool {
    !matches!(class, Some(Class::ClinicallyVisible))
}

/// `changes` split into those applied at once and those that wait for a reviewer, by the class
/// `class_of` gives each change's point.
pub fn split(
    changes: &[SettingChange],
    class_of: impl Fn(&SettingChange) -> Option<Class>,
) -> (Vec<SettingChange>, Vec<SettingChange>) {
    changes
        .iter()
        .cloned()
        .partition(|change| applies_at_once(class_of(change)))
}

/// The override package of `scope`, under the country prefix `prefix` (the first part of the
/// base package names, e.g. `ug`): `ug.facility.kam013` or `ug.district.<code>`. `None` for a
/// scope with no override layer (national, a program) or a code that cannot name a package.
pub fn package_for(prefix: &str, scope: &Scope) -> Option<String> {
    let name = match scope {
        Scope::Facility { facility } => format!("{prefix}.facility.{}", facility.to_lowercase()),
        Scope::District { district } => format!("{prefix}.district.{}", district.to_lowercase()),
        Scope::National | Scope::Program { .. } => return None,
    };
    valid_name(&name).then_some(name)
}

/// Where a request for clinically visible changes stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestStatus {
    /// Waiting for a district or central reviewer.
    Pending,
    /// Approved, applied and published.
    Approved,
    /// Turned down, with why.
    Rejected,
}

impl fmt::Display for RequestStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        })
    }
}

/// A scope's clinically visible changes, waiting for a reviewer with `metadata.review` and
/// `metadata.approve` at the district or central (ADR 0067). Once approved they are applied key
/// by key on top of the scope's settings then, and published as its next version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// Its id.
    pub id: String,
    /// The scope whose settings it changes.
    pub scope: Scope,
    /// The scope's override package.
    pub package: String,
    /// What it changes.
    pub changes: Vec<SettingChange>,
    /// Who asked.
    pub requested_by: String,
    /// When.
    pub requested_at: Timestamp,
    /// Where it stands.
    pub status: RequestStatus,
    /// Who approved or rejected it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    /// When.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<Timestamp>,
    /// Why it was rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The override package version that applied it, `name@version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

/// Why a request cannot be decided.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestRefused {
    /// Already approved or rejected.
    #[error("the request is already {0}")]
    Decided(RequestStatus),
    /// The person who asked tried to decide it.
    #[error("whoever asked for a change may not approve or reject it")]
    Requester,
    /// A rejection without a reason, or no one deciding.
    #[error("who decides, and why a request is rejected, must be given")]
    Incomplete,
}

impl Request {
    fn decide(&mut self, by: &str, now: Timestamp) -> Result<(), RequestRefused> {
        if self.status != RequestStatus::Pending {
            return Err(RequestRefused::Decided(self.status));
        }
        if by.trim().is_empty() {
            return Err(RequestRefused::Incomplete);
        }
        if by == self.requested_by {
            return Err(RequestRefused::Requester);
        }
        self.decided_by = Some(by.to_owned());
        self.decided_at = Some(now);
        Ok(())
    }

    /// Whether `by` may decide it now.
    pub fn decidable(&self, by: &str) -> Result<(), RequestRefused> {
        self.clone().decide(by, self.requested_at)
    }

    /// `by`, who did not ask, approves it; `published` applied it.
    pub fn approve(
        &mut self,
        by: &str,
        published: &str,
        now: Timestamp,
    ) -> Result<(), RequestRefused> {
        self.decide(by, now)?;
        self.status = RequestStatus::Approved;
        self.published = Some(published.to_owned());
        Ok(())
    }

    /// `by`, who did not ask, rejects it for `reason`.
    pub fn reject(&mut self, by: &str, reason: &str, now: Timestamp) -> Result<(), RequestRefused> {
        if reason.trim().is_empty() {
            return Err(RequestRefused::Incomplete);
        }
        self.decide(by, now)?;
        self.status = RequestStatus::Rejected;
        self.reason = Some(reason.trim().to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
