//! Immutable mock controls. Decoding supplied values never reads process state.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use carina_core::provider::Sent;
use carina_core::provider_text::Retryability;
use carina_core::resource::ResourceId;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum CreateMode {
    #[default]
    Success,
    NotCreated,
    IdentifierReported,
    Pending,
    MalformedPending,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ResumeMode {
    #[default]
    Resumed,
    Resend,
    IdentifierReportedReadFailed,
    NoResource,
    NotCreated,
    Unchanged,
    MalformedPending,
    Pending,
    Unsupported(String),
}

/// A managed-read answer enabled only after this resource's injected update failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryReadAnswer {
    Absent,
    NotFoundError,
    Failure,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SentAttributes {
    #[default]
    All,
    Only(BTreeSet<String>),
}

impl SentAttributes {
    pub(crate) fn sent(&self) -> Sent {
        match self {
            Self::All => Sent::AllRequestAttributes,
            Self::Only(keys) => Sent::Only(keys.clone()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceSelector {
    Any,
    Address(String),
}

impl ResourceSelector {
    pub fn parse(value: impl Into<String>) -> Self {
        let value = value.into();
        if value == "*" {
            Self::Any
        } else {
            Self::Address(value)
        }
    }

    fn parse_control(value: &str) -> Option<Self> {
        let valid = value == "*"
            || (value.split('.').count() >= 3
                && !value.split('.').any(str::is_empty)
                && !value.chars().any(|ch| ch.is_whitespace() || ch == '*'));
        valid.then(|| Self::parse(value))
    }

    pub(crate) fn matches(&self, id: &ResourceId) -> bool {
        let Some(identity) = id.identity_str() else {
            return false;
        };
        match self {
            Self::Any => true,
            Self::Address(address) => {
                *address == format!("{}.{}", id.resource_type, identity)
                    || *address == format!("{}.{}.{}", id.provider, id.resource_type, identity)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanicOperation {
    Read,
    Create,
    Update,
    Delete,
}

impl PanicOperation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedPanic {
    pub operation: PanicOperation,
    pub selector: ResourceSelector,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedDelay {
    // Delays historically match only the short, exact resource address.
    pub address: String,
    pub duration: Duration,
}

impl SelectedDelay {
    pub(crate) fn for_resource(&self, id: &ResourceId) -> Option<Duration> {
        id.identity_str()
            .filter(|identity| self.address == format!("{}.{}", id.resource_type, identity))
            .map(|_| self.duration)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartialResult {
    pub selector: ResourceSelector,
    pub missing_attributes: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MockObservations {
    pub operation_log: Option<PathBuf>,
    pub delete_log: Option<PathBuf>,
    pub update_patch_log: Option<PathBuf>,
    pub update_request_log: Option<PathBuf>,
    pub create_ready: Option<PathBuf>,
    pub create_entry_snapshot: Option<CreateEntrySnapshot>,
    pub read_ready: Option<PathBuf>,
    pub delete_ready: Option<PathBuf>,
    pub read_outcome: Option<PathBuf>,
    pub max_active: Option<PathBuf>,
    pub update_trace: Option<PathBuf>,
}

/// Copy host state at provider entry, before any create behavior or readiness signal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateEntrySnapshot {
    pub state_path: PathBuf,
    pub snapshot_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerListMutation {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MockBehavior {
    pub function_fail: bool,
    /// Fail only this declared function, so sibling calls can still succeed.
    pub function_fail_for: Option<String>,
    pub function_result_json: Option<String>,
    /// Supplied JSON is decoded when references are resolved, preserving lazy errors.
    pub reference_table: Option<String>,
    /// Provider-populated String-list output, decoded before creating an object.
    pub generated_strings: Option<String>,
    pub reference_echo_alias: bool,
    pub create_mode: CreateMode,
    /// Only `test.resource` creates get `{name}-{suffix}-id` as their output.
    pub identifier_suffix: Option<String>,
    pub resume_mode: ResumeMode,
    pub create_sent: SentAttributes,
    pub create_fail_for: Option<String>,
    pub read_fail_for: Option<ResourceSelector>,
    pub read_not_found_error_for: Option<ResourceSelector>,
    pub recovery_read_answer: Option<RecoveryReadAnswer>,
    pub update_fail_for: Option<ResourceSelector>,
    pub delete_fail_for: Option<ResourceSelector>,
    pub delete_fail_identifier: Option<String>,
    /// `CARINA_MOCK_PANIC_FOR`: comma-separated `operation:selector` entries.
    /// Operations: `read`, `create`, `update`, `delete`.
    /// Selectors accept `*` or a resource address, optionally prefixed with `mock.`.
    /// Mutations panic after the mock store is saved; reads panic before answering.
    pub panic_for: Vec<SelectedPanic>,
    /// Explicit classification for an injected delete failure.
    pub delete_retryability: Retryability,
    pub delete_timeout_for: Option<ResourceSelector>,
    pub create_delay: Option<SelectedDelay>,
    pub create_release: Option<PathBuf>,
    pub read_delay: Option<SelectedDelay>,
    pub delete_delay: Option<SelectedDelay>,
    pub delete_release: Option<PathBuf>,
    pub partial_create: Option<PartialResult>,
    pub partial_update: Option<PartialResult>,
    pub update_delay: Option<Duration>,
    pub update_result_identifier: Option<String>,
    pub server_list_mutation: Option<ServerListMutation>,
    pub observations: MockObservations,
}

impl MockBehavior {
    pub fn with_reference_table(mut self, table: crate::references::ReferenceTable) -> Self {
        self.reference_table = Some(
            serde_json::to_string(&table).expect("mock reference table must serialize as JSON"),
        );
        self
    }
}

#[derive(Debug)]
pub struct DecodedMockControls {
    pub state_file: Option<PathBuf>,
    pub behavior: MockBehavior,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MockControlError {
    variable: &'static str,
    accepted: &'static str,
}

impl std::fmt::Display for MockControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Invalid {}: accepted values are {}",
            self.variable, self.accepted,
        )
    }
}

impl std::error::Error for MockControlError {}

/// Decode the historical controls from the invocation's environment snapshot.
/// Legacy controls retain their defaults for missing/non-Unicode strings;
/// managed-read and panic controls reject invalid supplied values. Paths preserve
/// native OS strings. Environment capture belongs to the executable.
pub fn decode_controls(
    environment: &carina_core::EnvironmentSnapshot,
) -> Result<DecodedMockControls, MockControlError> {
    let raw = |key: &str| environment.get(&format!("CARINA_MOCK_{key}"));
    let text = |key: &str| raw(key).and_then(|value| value.to_str()).map(str::to_owned);
    let path = |key: &str| raw(key).map(PathBuf::from);
    let millis = |key: &str| {
        text(key)
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .map(Duration::from_millis)
    };
    let delay = |selector, duration| {
        Some(SelectedDelay {
            address: text(selector)?,
            duration: millis(duration)?,
        })
    };
    let partial = |selector, missing| {
        Some(PartialResult {
            selector: ResourceSelector::parse(text(selector)?),
            missing_attributes: text(missing)
                .map(|value| split_list(&value))
                .unwrap_or_else(|| vec!["computed".to_owned()]),
        })
    };
    let read_selector = |key: &'static str, variable| {
        let Some(value) = raw(key) else {
            return Ok(None);
        };
        let error = MockControlError {
            variable,
            accepted: "* or namespace.type.identity (optionally prefixed with provider.)",
        };
        let value = value.to_str().ok_or_else(|| error.clone())?;
        ResourceSelector::parse_control(value)
            .map(Some)
            .ok_or(error)
    };
    let recovery_read_answer = match raw("RECOVERY_READ_ANSWER").map(|value| value.to_str()) {
        None => None,
        Some(Some("absent")) => Some(RecoveryReadAnswer::Absent),
        Some(Some("not_found_error")) => Some(RecoveryReadAnswer::NotFoundError),
        Some(Some("failure")) => Some(RecoveryReadAnswer::Failure),
        Some(_) => {
            return Err(MockControlError {
                variable: "CARINA_MOCK_RECOVERY_READ_ANSWER",
                accepted: "absent, not_found_error, failure",
            });
        }
    };
    let panic_for = match raw("PANIC_FOR") {
        None => Vec::new(),
        Some(value) => {
            let error = MockControlError {
                variable: "CARINA_MOCK_PANIC_FOR",
                accepted: "comma-separated operation:selector entries (operation: read, create, update, delete; selector: * or namespace.type.identity, optionally prefixed with provider.)",
            };
            value
                .to_str()
                .ok_or_else(|| error.clone())?
                .split(',')
                .map(|entry| {
                    let (operation, selector) =
                        entry.trim().split_once(':').ok_or_else(|| error.clone())?;
                    let operation = match operation {
                        "read" => PanicOperation::Read,
                        "create" => PanicOperation::Create,
                        "update" => PanicOperation::Update,
                        "delete" => PanicOperation::Delete,
                        _ => return Err(error.clone()),
                    };
                    let selector =
                        ResourceSelector::parse_control(selector).ok_or_else(|| error.clone())?;
                    Ok(SelectedPanic {
                        operation,
                        selector,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok(DecodedMockControls {
        state_file: path("STATE_FILE"),
        behavior: MockBehavior {
            function_fail: text("FUNCTION_FAIL").as_deref() == Some("true"),
            function_fail_for: text("FUNCTION_FAIL_FOR"),
            function_result_json: text("FUNCTION_RESULT_JSON"),
            reference_table: text("REFERENCE_TABLE"),
            generated_strings: text("GENERATED_STRINGS"),
            reference_echo_alias: text("REFERENCE_ECHO_ALIAS").as_deref() == Some("true"),
            create_mode: match text("CREATE_MODE").as_deref() {
                Some("not_created") => CreateMode::NotCreated,
                Some("identifier_reported") => CreateMode::IdentifierReported,
                Some("pending") => CreateMode::Pending,
                Some("malformed_pending") => CreateMode::MalformedPending,
                Some(_) | None => CreateMode::Success,
            },
            identifier_suffix: text("IDENTIFIER_SUFFIX"),
            resume_mode: match text("RESUME_MODE").as_deref() {
                Some("resumed") | None => ResumeMode::Resumed,
                Some("resend") => ResumeMode::Resend,
                Some("identifier_reported_read_failed") => ResumeMode::IdentifierReportedReadFailed,
                Some("no_resource") => ResumeMode::NoResource,
                Some("not_created") => ResumeMode::NotCreated,
                Some("unchanged") => ResumeMode::Unchanged,
                Some("malformed_pending") => ResumeMode::MalformedPending,
                Some("pending") => ResumeMode::Pending,
                Some(unsupported) => ResumeMode::Unsupported(unsupported.to_owned()),
            },
            create_sent: match text("CREATE_SENT") {
                Some(value) if value != "all" => {
                    SentAttributes::Only(split_list(&value).into_iter().collect())
                }
                Some(_) | None => SentAttributes::All,
            },
            create_fail_for: text("CREATE_FAIL_FOR"),
            read_fail_for: read_selector("READ_FAIL_FOR", "CARINA_MOCK_READ_FAIL_FOR")?,
            read_not_found_error_for: read_selector(
                "READ_NOT_FOUND_ERROR_FOR",
                "CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR",
            )?,
            recovery_read_answer,
            update_fail_for: text("UPDATE_FAIL_FOR").map(ResourceSelector::parse),
            delete_fail_for: text("DELETE_FAIL_FOR").map(ResourceSelector::parse),
            delete_fail_identifier: text("DELETE_FAIL_IDENTIFIER"),
            panic_for,
            delete_retryability: if text("DELETE_DEPENDENCY_BLOCKED").as_deref() == Some("true") {
                Retryability::DependencyBlocked
            } else {
                Retryability::Unclassified
            },
            delete_timeout_for: text("DELETE_TIMEOUT_FOR").map(ResourceSelector::parse),
            create_delay: delay("CREATE_DELAY_MS_FOR", "CREATE_DELAY_MS"),
            create_release: path("CREATE_RELEASE_PATH"),
            read_delay: delay("READ_DELAY_MS_FOR", "READ_DELAY_MS"),
            delete_delay: delay("DELETE_DELAY_MS_FOR", "DELETE_DELAY_MS"),
            delete_release: path("DELETE_RELEASE_PATH"),
            partial_create: partial("PARTIAL_CREATE_FOR", "PARTIAL_CREATE_MISSING"),
            partial_update: partial("PARTIAL_UPDATE_FOR", "PARTIAL_UPDATE_MISSING"),
            update_delay: millis("UPDATE_DELAY_MS"),
            update_result_identifier: text("UPDATE_RESULT_IDENTIFIER"),
            server_list_mutation: text("UPDATE_SERVER_LIST_OUT_OF_BAND_KEY").map(|key| {
                ServerListMutation {
                    key,
                    value: text("UPDATE_SERVER_LIST_OUT_OF_BAND_VALUE")
                        .unwrap_or_else(|| "enabled".to_owned()),
                }
            }),
            observations: MockObservations {
                operation_log: path("OP_LOG"),
                delete_log: path("DELETE_LOG"),
                update_patch_log: path("UPDATE_PATCH_LOG"),
                update_request_log: path("UPDATE_REQUEST_LOG"),
                create_ready: path("CREATE_READY_PATH"),
                create_entry_snapshot: path("CREATE_ENTRY_STATE_PATH")
                    .zip(path("CREATE_ENTRY_SNAPSHOT_PATH"))
                    .map(|(state_path, snapshot_path)| CreateEntrySnapshot {
                        state_path,
                        snapshot_path,
                    }),
                read_ready: path("READ_READY_PATH"),
                delete_ready: path("DELETE_READY_PATH"),
                read_outcome: path("READ_OUTCOME_PATH"),
                max_active: path("MAX_ACTIVE_PATH"),
                update_trace: path("UPDATE_TRACE_PATH"),
            },
        },
    })
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_for_decodes_operations_and_resource_selectors() {
        assert!(
            decode_controls(&carina_core::EnvironmentSnapshot::empty())
                .unwrap()
                .behavior
                .panic_for
                .is_empty()
        );
        let environment = carina_core::EnvironmentSnapshot::new([(
            "CARINA_MOCK_PANIC_FOR".to_owned(),
            "read:test.resource.a, create:mock.test.resource.b,update:*, delete:test.resource.c"
                .into(),
        )]);
        assert_eq!(
            decode_controls(&environment).unwrap().behavior.panic_for,
            vec![
                SelectedPanic {
                    operation: PanicOperation::Read,
                    selector: ResourceSelector::parse("test.resource.a"),
                },
                SelectedPanic {
                    operation: PanicOperation::Create,
                    selector: ResourceSelector::parse("mock.test.resource.b"),
                },
                SelectedPanic {
                    operation: PanicOperation::Update,
                    selector: ResourceSelector::Any,
                },
                SelectedPanic {
                    operation: PanicOperation::Delete,
                    selector: ResourceSelector::parse("test.resource.c"),
                },
            ],
        );
    }

    #[test]
    fn panic_for_rejects_invalid_operations_and_selectors() {
        for value in [
            "",
            "resume:test.resource.a",
            "READ:test.resource.a",
            "read",
            "read:",
            "read:unknown",
            "read:test.resource.",
            "read:test.resource.*",
            "read:test.resource.a,",
            "read:test.resource.a,invalid:test.resource.b",
        ] {
            let environment = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_PANIC_FOR".to_owned(),
                value.into(),
            )]);
            assert_eq!(
                decode_controls(&environment).unwrap_err().to_string(),
                "Invalid CARINA_MOCK_PANIC_FOR: accepted values are comma-separated operation:selector entries (operation: read, create, update, delete; selector: * or namespace.type.identity, optionally prefixed with provider.)",
                "invalid control: {value:?}",
            );
        }
    }

    #[test]
    fn read_fail_for_decodes_exact_and_wildcard_selectors() {
        assert_eq!(
            decode_controls(&carina_core::EnvironmentSnapshot::empty())
                .unwrap()
                .behavior
                .read_fail_for,
            None
        );
        for selector in ["*", "test.resource.r", "mock.test.resource.r"] {
            let values = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_READ_FAIL_FOR".to_owned(),
                selector.into(),
            )]);
            assert_eq!(
                decode_controls(&values).unwrap().behavior.read_fail_for,
                Some(ResourceSelector::parse(selector))
            );
        }
    }

    #[test]
    fn read_not_found_error_for_decodes_exact_and_wildcard_selectors() {
        assert_eq!(
            decode_controls(&carina_core::EnvironmentSnapshot::empty())
                .unwrap()
                .behavior
                .read_not_found_error_for,
            None
        );
        for selector in ["*", "test.resource.r", "mock.test.resource.r"] {
            let values = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR".to_owned(),
                selector.into(),
            )]);
            assert_eq!(
                decode_controls(&values)
                    .unwrap()
                    .behavior
                    .read_not_found_error_for,
                Some(ResourceSelector::parse(selector))
            );
        }
    }

    #[test]
    fn recovery_read_answer_decodes_all_answers() {
        assert_eq!(
            decode_controls(&carina_core::EnvironmentSnapshot::empty())
                .unwrap()
                .behavior
                .recovery_read_answer,
            None
        );
        for (value, expected) in [
            ("absent", RecoveryReadAnswer::Absent),
            ("not_found_error", RecoveryReadAnswer::NotFoundError),
            ("failure", RecoveryReadAnswer::Failure),
        ] {
            let environment = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_RECOVERY_READ_ANSWER".to_owned(),
                value.into(),
            )]);
            assert_eq!(
                decode_controls(&environment)
                    .unwrap()
                    .behavior
                    .recovery_read_answer,
                Some(expected),
            );
        }
    }

    #[test]
    fn recovery_read_answer_rejects_unknown_values() {
        for value in ["", "absnet", "present", "ABSENT"] {
            let environment = carina_core::EnvironmentSnapshot::new([(
                "CARINA_MOCK_RECOVERY_READ_ANSWER".to_owned(),
                value.into(),
            )]);
            assert_eq!(
                decode_controls(&environment).unwrap_err().to_string(),
                "Invalid CARINA_MOCK_RECOVERY_READ_ANSWER: accepted values are absent, not_found_error, failure",
            );
        }
    }

    #[test]
    fn read_failure_selectors_reject_unknown_values() {
        for variable in [
            "CARINA_MOCK_READ_FAIL_FOR",
            "CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR",
        ] {
            for value in [
                "",
                "unknown",
                "test.resource.",
                "test..r",
                "test.resource.*",
            ] {
                let environment =
                    carina_core::EnvironmentSnapshot::new([(variable.to_owned(), value.into())]);
                assert_eq!(
                    decode_controls(&environment).unwrap_err().to_string(),
                    format!(
                        "Invalid {variable}: accepted values are * or namespace.type.identity (optionally prefixed with provider.)"
                    ),
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn strict_mock_controls_reject_non_unicode_values() {
        use std::os::unix::ffi::OsStringExt;

        for variable in [
            "CARINA_MOCK_RECOVERY_READ_ANSWER",
            "CARINA_MOCK_READ_FAIL_FOR",
            "CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR",
            "CARINA_MOCK_PANIC_FOR",
        ] {
            let environment = carina_core::EnvironmentSnapshot::new([(
                variable.to_owned(),
                std::ffi::OsString::from_vec(vec![0xff]),
            )]);
            let message = decode_controls(&environment).unwrap_err().to_string();
            assert!(message.contains(variable), "{message}");
            assert!(message.contains("accepted values"), "{message}");
        }
    }

    #[test]
    fn identifier_suffix_control_is_independent_of_create_mode() {
        for (mode, expected) in [
            ("success", CreateMode::Success),
            ("identifier_reported", CreateMode::IdentifierReported),
            ("pending", CreateMode::Pending),
        ] {
            let environment = carina_core::EnvironmentSnapshot::new([
                ("CARINA_MOCK_CREATE_MODE".to_owned(), mode.into()),
                ("CARINA_MOCK_IDENTIFIER_SUFFIX".to_owned(), "v2".into()),
            ]);
            let behavior = decode_controls(&environment).unwrap().behavior;
            assert_eq!(behavior.create_mode, expected);
            assert_eq!(behavior.identifier_suffix.as_deref(), Some("v2"));
        }
    }

    #[test]
    fn delete_failure_retryability_requires_explicit_control() {
        use carina_core::provider_text::Retryability;
        for (control, expected) in [
            (None, Retryability::Unclassified),
            (Some("false"), Retryability::Unclassified),
            (Some("true"), Retryability::DependencyBlocked),
        ] {
            let mut values = std::collections::BTreeMap::<String, std::ffi::OsString>::from([(
                "CARINA_MOCK_DELETE_FAIL_FOR".to_string(),
                "test.resource.DependencyViolation".into(),
            )]);
            if let Some(control) = control {
                values.insert(
                    "CARINA_MOCK_DELETE_DEPENDENCY_BLOCKED".into(),
                    control.into(),
                );
            }
            assert_eq!(
                decode_controls(&carina_core::EnvironmentSnapshot::new(values))
                    .unwrap()
                    .behavior
                    .delete_retryability,
                expected
            );
        }
    }

    #[test]
    fn decodes_all_mock_controls_from_supplied_values() {
        let raw = [
            (
                "REFERENCE_TABLE",
                "{\"alias/example\":{\"Ok\":{\"Resolved\":\"key/example\"}}}",
            ),
            ("REFERENCE_ECHO_ALIAS", "true"),
            ("STATE_FILE", "state.json"),
            ("CREATE_MODE", "identifier_reported"),
            ("RESUME_MODE", "resend"),
            ("CREATE_SENT", "name,password"),
            ("CREATE_FAIL_FOR", "test.resource.a"),
            ("UPDATE_FAIL_FOR", "*"),
            ("DELETE_FAIL_FOR", "mock.test.resource.a"),
            ("DELETE_FAIL_IDENTIFIER", "old-id"),
            ("PANIC_FOR", "update:test.resource.a"),
            ("DELETE_DEPENDENCY_BLOCKED", "true"),
            ("DELETE_TIMEOUT_FOR", "test.resource.timeout"),
            ("CREATE_DELAY_MS_FOR", "test.resource.create"),
            ("CREATE_DELAY_MS", "11"),
            ("CREATE_RELEASE_PATH", "create.release"),
            ("READ_DELAY_MS_FOR", "test.resource.read"),
            ("READ_DELAY_MS", "12"),
            ("DELETE_DELAY_MS_FOR", "test.resource.delete"),
            ("DELETE_DELAY_MS", "13"),
            ("DELETE_RELEASE_PATH", "delete.release"),
            ("CREATE_READY_PATH", "create.ready"),
            ("CREATE_ENTRY_STATE_PATH", "carina.state.json"),
            ("CREATE_ENTRY_SNAPSHOT_PATH", "create.entry.json"),
            ("READ_READY_PATH", "read.ready"),
            ("DELETE_READY_PATH", "delete.ready"),
            ("READ_OUTCOME_PATH", "read.outcome"),
            ("PARTIAL_CREATE_FOR", "*"),
            ("PARTIAL_CREATE_MISSING", "computed,name"),
            ("PARTIAL_UPDATE_FOR", "mock.test.resource.a"),
            ("PARTIAL_UPDATE_MISSING", "computed"),
            ("FUNCTION_FAIL", "true"),
            ("FUNCTION_FAIL_FOR", "kms.decrypt"),
            ("FUNCTION_RESULT_JSON", "\"private-function-result\""),
            ("OP_LOG", "operations.log"),
            ("DELETE_LOG", "deletes.log"),
            ("UPDATE_PATCH_LOG", "patch.log"),
            ("UPDATE_REQUEST_LOG", "request.log"),
            ("UPDATE_DELAY_MS", "14"),
            ("MAX_ACTIVE_PATH", "max"),
            ("UPDATE_TRACE_PATH", "trace"),
            ("UPDATE_RESULT_IDENTIFIER", "new-id"),
            ("UPDATE_SERVER_LIST_OUT_OF_BAND_KEY", "extra"),
            ("UPDATE_SERVER_LIST_OUT_OF_BAND_VALUE", "yes"),
        ];
        let values = carina_core::EnvironmentSnapshot::new(
            raw.into_iter()
                .map(|(key, value)| (format!("CARINA_MOCK_{key}"), value.into())),
        );
        let DecodedMockControls {
            state_file,
            behavior,
        } = decode_controls(&values).unwrap();
        assert_eq!(state_file, Some(PathBuf::from("state.json")));
        assert_eq!(
            behavior,
            MockBehavior {
                function_fail: true,
                function_fail_for: Some("kms.decrypt".into()),
                function_result_json: Some("\"private-function-result\"".into()),
                reference_table: Some(
                    "{\"alias/example\":{\"Ok\":{\"Resolved\":\"key/example\"}}}".to_owned()
                ),
                generated_strings: None,
                reference_echo_alias: true,
                create_mode: CreateMode::IdentifierReported,
                identifier_suffix: None,
                resume_mode: ResumeMode::Resend,
                create_sent: SentAttributes::Only(
                    ["name".to_owned(), "password".to_owned()].into()
                ),
                create_fail_for: Some("test.resource.a".to_owned()),
                read_fail_for: None,
                read_not_found_error_for: None,
                recovery_read_answer: None,
                update_fail_for: Some(ResourceSelector::Any),
                delete_fail_for: Some(ResourceSelector::Address("mock.test.resource.a".to_owned())),
                delete_fail_identifier: Some("old-id".to_owned()),
                panic_for: vec![SelectedPanic {
                    operation: PanicOperation::Update,
                    selector: ResourceSelector::parse("test.resource.a"),
                }],
                delete_retryability: Retryability::DependencyBlocked,
                delete_timeout_for: Some(ResourceSelector::Address(
                    "test.resource.timeout".to_owned()
                )),
                create_delay: Some(SelectedDelay {
                    address: "test.resource.create".to_owned(),
                    duration: Duration::from_millis(11)
                }),
                create_release: Some("create.release".into()),
                read_delay: Some(SelectedDelay {
                    address: "test.resource.read".to_owned(),
                    duration: Duration::from_millis(12)
                }),
                delete_delay: Some(SelectedDelay {
                    address: "test.resource.delete".to_owned(),
                    duration: Duration::from_millis(13)
                }),
                delete_release: Some("delete.release".into()),
                partial_create: Some(PartialResult {
                    selector: ResourceSelector::Any,
                    missing_attributes: vec!["computed".to_owned(), "name".to_owned()]
                }),
                partial_update: Some(PartialResult {
                    selector: ResourceSelector::Address("mock.test.resource.a".to_owned()),
                    missing_attributes: vec!["computed".to_owned()]
                }),
                update_delay: Some(Duration::from_millis(14)),
                update_result_identifier: Some("new-id".to_owned()),
                server_list_mutation: Some(ServerListMutation {
                    key: "extra".to_owned(),
                    value: "yes".to_owned()
                }),
                observations: MockObservations {
                    operation_log: Some("operations.log".into()),
                    delete_log: Some("deletes.log".into()),
                    update_patch_log: Some("patch.log".into()),
                    update_request_log: Some("request.log".into()),
                    create_ready: Some("create.ready".into()),
                    create_entry_snapshot: Some(CreateEntrySnapshot {
                        state_path: "carina.state.json".into(),
                        snapshot_path: "create.entry.json".into(),
                    }),
                    read_ready: Some("read.ready".into()),
                    delete_ready: Some("delete.ready".into()),
                    read_outcome: Some("read.outcome".into()),
                    max_active: Some("max".into()),
                    update_trace: Some("trace".into()),
                },
            }
        );
    }
}
