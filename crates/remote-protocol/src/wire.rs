//! Versioned remote messages. These types describe the contract; they do not admit work.

use std::borrow::Cow;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use solidcraft_ui_intent::{DragPayload, DropTarget, FocusReason, Frame, NodeId, Phase, SelectMode, ValueData};

pub const MAX_CONTROL_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_HTTP_HANDLERS: usize = 16;
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

/// Canonical decimal string, never a JSON number (including for small values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Counter(pub u64);

impl std::str::FromStr for Counter {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() || value.len() > 20 || (value.len() > 1 && value.starts_with('0')) || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err("expected a canonical unsigned decimal string");
        }
        value.parse().map(Self).map_err(|_| "counter exceeds u64")
    }
}

impl Serialize for Counter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Counter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Decimal;
        impl de::Visitor<'_> for Decimal {
            type Value = Counter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a canonical unsigned decimal string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Counter, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(Decimal)
    }
}

macro_rules! opaque_id {
    ($($name:ident),* $(,)?) => {$ (
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);
    )*};
}
opaque_id!(WorkspaceResourceId, PageId, SnapshotId, SceneId);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WriterLease(pub String);

impl std::fmt::Debug for WriterLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WriterLease([redacted])")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub edit: bool,
    pub writer_lease: bool,
    pub snapshots: bool,
    pub scenes: bool,
    pub cancel_running_operation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientIdentity {
    pub protocol_version: ProtocolVersion,
    pub asset_build_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handshake {
    pub protocol_version: ProtocolVersion,
    pub asset_build_id: Option<String>,
    pub server_epoch: String,
    pub capabilities: Capabilities,
}
impl Handshake {
    /// A missing bundle cannot establish that the client and server match.
    pub fn check_client(&self, client: &ClientIdentity) -> Result<(), RefusalCode> {
        if self.protocol_version.major != client.protocol_version.major {
            return Err(RefusalCode::ProtocolMismatch);
        }
        match (&self.asset_build_id, &client.asset_build_id) {
            (Some(server), Some(client)) if !server.is_empty() && server == client => Ok(()),
            _ => Err(RefusalCode::BuildMismatch),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Starting,
    Ready,
    Stopping,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistenceState {
    pub dirty: bool,
    pub saved_revision: Option<Counter>,
    pub recovery_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRef {
    pub snapshot_id: SnapshotId,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneRef {
    pub scene_id: SceneId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateHead {
    pub server_epoch: String,
    pub document_id: String,
    pub document_revision: Counter,
    pub snapshot: Option<SnapshotRef>,
    pub lifecycle: Lifecycle,
    pub persistence: PersistenceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    InvalidHost,
    InvalidOrigin,
    Unauthenticated,
    InvalidRequest,
    UnsupportedMediaType,
    BodyTooLarge,
    RequestTimeout,
    Busy,
    NotFound,
    MethodNotAllowed,
    UnsupportedAction,
    ProtocolMismatch,
    BuildMismatch,
    EpochChanged,
    Internal,
}
impl RefusalCode {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidHost => "Invalid host",
            Self::InvalidOrigin => "Invalid origin",
            Self::Unauthenticated => "Authentication required",
            Self::InvalidRequest => "Invalid request",
            Self::UnsupportedMediaType => "Unsupported media type",
            Self::BodyTooLarge => "Request body too large",
            Self::RequestTimeout => "Request timed out",
            Self::Busy => "Server busy",
            Self::NotFound => "Not found",
            Self::MethodNotAllowed => "Method not allowed",
            Self::UnsupportedAction => "Action not supported",
            Self::ProtocolMismatch => "Protocol version mismatch",
            Self::BuildMismatch => "Asset build mismatch",
            Self::EpochChanged => "Server epoch changed",
            Self::Internal => "Internal error",
        }
    }
}

/// A pre-admission refusal. The server uses constant text and includes no request data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub code: RefusalCode,
    pub message: Cow<'static, str>,
    pub admitted: bool,
}
impl Refusal {
    pub fn unadmitted(code: RefusalCode) -> Self {
        Self { code, message: Cow::Borrowed(code.message()), admitted: false }
    }
}

/// Semantic instance identity adapted at the wire boundary, not in ui-intent's local serde.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiEpoch {
    pub module: String,
    pub instance: Counter,
}
impl From<solidcraft_ui_intent::InstanceEpoch> for UiEpoch {
    fn from(value: solidcraft_ui_intent::InstanceEpoch) -> Self {
        Self { module: value.module, instance: Counter(value.instance) }
    }
}
impl From<UiEpoch> for solidcraft_ui_intent::InstanceEpoch {
    fn from(value: UiEpoch) -> Self {
        Self { module: value.module, instance: value.instance.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiIntent {
    pub node: NodeId,
    pub instance: UiEpoch,
    pub act: UiAct,
    pub phase: Phase,
}

/// Only semantic actions, never arbitrary command names or native file paths.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum UiAct {
    Activate,
    Set(ValueData),
    Select { ids: Vec<NodeId>, mode: SelectMode },
    Pick(Vec<String>),
    Move { items: Vec<NodeId>, to: DropTarget },
    Drop { payload: DragPayload, to: DropTarget },
    Rename(String),
    Expand(bool),
    Focus,
    Hover(bool),
    Dismiss,
    Gesture(GesturePhase),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GesturePhase {
    Start,
    Update { dt_ms: Counter },
    End,
}

/// Canvas acts carry untyped payloads and are not part of this bounded action vocabulary.
impl TryFrom<solidcraft_ui_intent::Intent> for UiIntent {
    type Error = RefusalCode;
    fn try_from(value: solidcraft_ui_intent::Intent) -> Result<Self, Self::Error> {
        use solidcraft_ui_intent::{Act, GesturePhase as NativeGesture};
        let act = match value.act {
            Act::Activate => UiAct::Activate,
            Act::Set(value) => UiAct::Set(value),
            Act::Select { ids, mode } => UiAct::Select { ids, mode },
            Act::Pick(ids) => UiAct::Pick(ids),
            Act::Move { items, to } => UiAct::Move { items, to },
            Act::Drop { payload, to } => UiAct::Drop { payload, to },
            Act::Rename(value) => UiAct::Rename(value),
            Act::Expand(value) => UiAct::Expand(value),
            Act::Focus => UiAct::Focus,
            Act::Hover(value) => UiAct::Hover(value),
            Act::Dismiss => UiAct::Dismiss,
            Act::Gesture(phase) => UiAct::Gesture(match phase {
                NativeGesture::Start => GesturePhase::Start,
                NativeGesture::Update { dt_ms } => GesturePhase::Update { dt_ms: Counter(dt_ms) },
                NativeGesture::End => GesturePhase::End,
            }),
            Act::Canvas(_) => return Err(RefusalCode::UnsupportedAction),
        };
        Ok(Self { node: value.node, instance: value.instance.into(), act, phase: value.phase })
    }
}

impl From<UiIntent> for solidcraft_ui_intent::Intent {
    fn from(value: UiIntent) -> Self {
        use solidcraft_ui_intent::{Act, GesturePhase as NativeGesture};
        let act = match value.act {
            UiAct::Activate => Act::Activate,
            UiAct::Set(value) => Act::Set(value),
            UiAct::Select { ids, mode } => Act::Select { ids, mode },
            UiAct::Pick(ids) => Act::Pick(ids),
            UiAct::Move { items, to } => Act::Move { items, to },
            UiAct::Drop { payload, to } => Act::Drop { payload, to },
            UiAct::Rename(value) => Act::Rename(value),
            UiAct::Expand(value) => Act::Expand(value),
            UiAct::Focus => Act::Focus,
            UiAct::Hover(value) => Act::Hover(value),
            UiAct::Dismiss => Act::Dismiss,
            UiAct::Gesture(phase) => Act::Gesture(match phase {
                GesturePhase::Start => NativeGesture::Start,
                GesturePhase::Update { dt_ms } => NativeGesture::Update { dt_ms: dt_ms.0 },
                GesturePhase::End => NativeGesture::End,
            }),
        };
        Self { node: value.node, instance: value.instance.into(), act, phase: value.phase }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    UiIntent { intent: UiIntent },
    // Empty structs make serde reject extra fields on otherwise fieldless tagged actions.
    OpenBox {},
    Undo {},
    Redo {},
    CancelTool {},
    RetryView {},
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationRequest {
    #[serde(flatten)]
    pub client: ClientIdentity,
    pub server_epoch: String,
    pub writer_lease: WriterLease,
    pub operation_seq: Counter,
    pub document_id: String,
    pub expected_revision: Counter,
    pub snapshot_id: SnapshotId,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LeaseAction {
    Acquire {},
    Resume { writer_lease: WriterLease },
    TakeOver {},
    Release { writer_lease: WriterLease },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRequest {
    #[serde(flatten)]
    pub client: ClientIdentity,
    pub server_epoch: String,
    pub page_id: PageId,
    pub action: LeaseAction,
}
/// The lease is returned only to the acquiring page, never in status or snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum LeaseReply {
    Granted { writer_lease: WriterLease },
    Resumed {},
    Released {},
    Refused { code: RefusalCode },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperationStatus {
    Pending { operation_seq: Counter },
    Complete { operation_seq: Counter, model: ModelOutcome, view: ViewOutcome, persistence: PersistenceOutcome },
    ReplayExpired { operation_seq: Counter },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelOutcome {
    Applied { document_id: String, document_revision: Counter },
    Refused { code: RefusalCode, document_id: String, document_revision: Counter },
    Failed { state_certainty: StateCertainty, document_id: String, document_revision: Counter },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateCertainty {
    Unchanged,
    Changed,
    Unknown,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewOutcome {
    Ready { snapshot: SnapshotRef },
    Pending {},
    Failed {},
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersistenceOutcome {
    State { persistence: PersistenceState },
    FileWriteFailed { persistence: PersistenceState },
}

/// Persistent presentation only. Transient effects are delivered separately.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub snapshot_id: SnapshotId,
    pub server_epoch: String,
    pub document_id: String,
    pub document_revision: Counter,
    pub persistence: PersistenceState,
    pub capabilities: Capabilities,
    pub scene: Option<SceneRef>,
    /// Effects up to and including this cursor predate a fresh attachment.
    pub effect_cursor: Counter,
    #[serde(with = "semantic_frame")]
    pub frame: Frame,
}

/// Only browser-owned presentation effects can cross the boundary. WakeAfter stays native.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PresentationEffect {
    FocusRequest { node: NodeId, reason: FocusReason },
    OpenMenu { target: NodeId, context: serde_json::Value },
    Close {},
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectEnvelope {
    pub server_epoch: String,
    pub effect_id: Counter,
    pub snapshot_id: SnapshotId,
    pub instance: UiEpoch,
    pub operation_seq: Option<Counter>,
    pub effect: PresentationEffect,
}

/// Per-attachment deduplication. Effect IDs are strictly increasing across the server epoch.
/// Recreate on attach using the snapshot's cursor; late out-of-order effects are stale.
#[derive(Debug)]
pub struct EffectTracker {
    server_epoch: String,
    cursor: Counter,
}
impl EffectTracker {
    pub fn attach(snapshot: &Snapshot) -> Self {
        Self { server_epoch: snapshot.server_epoch.clone(), cursor: snapshot.effect_cursor }
    }
    /// Reject effects from another process, snapshot or module instance, and duplicates.
    pub fn accept(&mut self, effect: &EffectEnvelope, snapshot: &SnapshotId, instance: &UiEpoch) -> bool {
        if effect.server_epoch != self.server_epoch
            || effect.effect_id <= self.cursor
            || &effect.snapshot_id != snapshot
            || &effect.instance != instance
        {
            return false;
        }
        self.cursor = effect.effect_id;
        true
    }
}

// ui-intent keeps native numeric serde. Adapt only its known u64-bearing fields, leaving
// arbitrary canvas data and command parameters untouched. Do not reinterpret their numbers.
mod semantic_frame {
    use super::*;
    use serde_json::Value;

    pub fn serialize<S: Serializer>(frame: &Frame, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(frame).map_err(serde::ser::Error::custom)?;
        transform(&mut value, true).map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Frame, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        transform(&mut value, false).map_err(de::Error::custom)?;
        serde_json::from_value(value).map_err(de::Error::custom)
    }
    fn counter(value: &mut Value, encode: bool) -> Result<(), String> {
        if encode {
            let number = value.as_u64().ok_or("expected native u64")?;
            *value = Value::String(number.to_string());
        } else {
            let text = value.as_str().ok_or("expected decimal string")?;
            let number = text.parse::<Counter>()?;
            *value = Value::from(number.0);
        }
        Ok(())
    }
    fn transform(value: &mut Value, encode: bool) -> Result<(), String> {
        if let Some(modules) = value.get_mut("modules").and_then(Value::as_array_mut) {
            for module in modules {
                if let Some(instance) = module.get_mut("instance").and_then(|v| v.get_mut("instance")) {
                    counter(instance, encode)?;
                }
                if let Some(root) = module.get_mut("root") {
                    node(root, encode)?;
                }
            }
        }
        Ok(())
    }
    fn nodes(value: Option<&mut Value>, encode: bool) -> Result<(), String> {
        if let Some(items) = value.and_then(Value::as_array_mut) {
            for item in items {
                node(item, encode)?;
            }
        }
        Ok(())
    }
    fn node(value: &mut Value, encode: bool) -> Result<(), String> {
        let Some(kind) = value.get_mut("kind").and_then(Value::as_object_mut) else { return Ok(()) };
        for (variant, contents) in kind {
            match variant.as_str() {
                "group" | "focus_scope" | "modal" | "action_set" | "menu" => nodes(contents.get_mut("children"), encode)?,
                "feed" => nodes(contents.get_mut("entries"), encode)?,
                "notice" => {
                    nodes(contents.get_mut("actions"), encode)?;
                    if let Some(ms) = contents.get_mut("lifetime").and_then(|v| v.get_mut("timed")).and_then(|v| v.get_mut("ms")) {
                        counter(ms, encode)?;
                    }
                }
                "value" => {
                    if let Some(revision) = contents.get_mut("revision") {
                        counter(revision, encode)?;
                    }
                }
                "canvas" => {
                    if let Some(fallback) = contents.get_mut("fallback") {
                        node(fallback, encode)?;
                    }
                }
                "collection" => {
                    nodes(contents.get_mut("selection_actions"), encode)?;
                    if let Some(rows) = contents.get_mut("window").and_then(|v| v.get_mut("rows")).and_then(Value::as_array_mut) {
                        for row in rows {
                            nodes(row.get_mut("badges"), encode)?;
                            nodes(row.get_mut("actions"), encode)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
