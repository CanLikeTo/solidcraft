//! Hosted controller seam, owned `ToolBody` snapshot/intent adapter, and CPU scene projection
//! for M0/T02 (`CanLikeTo/solidcraft#3`).
//!
//! All borrowed `Field<'a>` trees and mutable `SolveApp`/`Session` state remain on the native
//! controller owner thread. Only owned `solidcraft-ui-intent` and `solidcraft-remote-protocol`
//! payloads cross the boundary.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use solidcraft_engine::{Sel, Session};
use solidcraft_remote_protocol::{
    DisplayBody, IntentOutcome, ProofAction, ProofIntentReply, ProofIntentRequest, ProofSnapshot, RefusalCode, ScenePayload, ToolPresentation,
};
use solidcraft_ui_intent::form::{Accessory, Element, Field, GeometryPick, PickOutcome, ResultSeverity};
use solidcraft_ui_intent::{
    Act, ActKind, Action, ActionRef, ActionSetPurpose, Availability, Cardinality, ChoiceOption, CommitPolicy, Described, Dimensions, Effect,
    Emphasis, Frame, GroupPurpose, Hints, Host, HostCaps, InputSource, InstanceEpoch, Intent, IntentSink, Lifetime, ModuleId, Node, NodeId, NodeKind,
    Phase, PointerPrecision, Role, Screen, Severity, Text, TextEntry, TextRole, UiAction, ValueData, ValueNode, ValueType,
};

use crate::dialogs::tool_body::{Picks, ToolBody};
use crate::dialogs::{self, DialogStepInput, PickSlots};
use crate::{HostedConfig, SolveApp};

/// Stable `ui-intent` module identifier for the hosted tool panel.
pub const TOOL_PANEL_MODULE: &str = "tool_panel";

const OK_NODE_PATH: &str = "tool_panel/actions/ok";
const CANCEL_NODE_PATH: &str = "tool_panel/actions/cancel";
const DEFAULT_BODY_COLOR: [u8; 3] = [174, 186, 202];
const SUPPORTED_OPEN_COMMANDS: &[&str] = &["solid.box"];

fn is_supported_open_command(command: &str) -> bool {
    SUPPORTED_OPEN_COMMANDS.contains(&command)
}

fn is_supported_edit_feature_kind(kind: &solidcraft_engine::doc::FeatureKind) -> bool {
    matches!(kind, solidcraft_engine::doc::FeatureKind::Box { .. })
}

/// Injective, deterministic encoder mapping any raw field identifier into a valid `ui-intent`
/// [`NodeId`] path segment (`[a-z0-9_.:-]+`).
pub fn encode_field_segment(raw: &str) -> String {
    if raw.is_empty() {
        return "_empty".into();
    }
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.' | b'-') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!(":{byte:02x}"));
        }
    }
    out
}

/// Build the full field ancestry [`NodeId`] for a field under `tool_panel/fields`.
pub fn field_node_id(ancestry: &[&str], field_id: &str) -> Result<NodeId, String> {
    let mut path = format!("{TOOL_PANEL_MODULE}/fields");
    for ancestor in ancestry {
        path.push('/');
        path.push_str(&encode_field_segment(ancestor));
    }
    path.push('/');
    path.push_str(&encode_field_segment(field_id));
    NodeId::new(path).map_err(|e| format!("invalid field node id for `{field_id}`: {e}"))
}

fn translate_label(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    solidcraft_ui_text::tr_label(raw).to_owned()
}

fn child_node_id(parent: &NodeId, segment: &str) -> Result<NodeId, String> {
    parent.child(&encode_field_segment(segment)).map_err(|e| format!("invalid child node id `{segment}` under `{parent}`: {e}"))
}

fn selection_summary(items: &[Sel]) -> String {
    if items.is_empty() {
        return "None".into();
    }
    items
        .iter()
        .map(|sel| match sel {
            Sel::Body { name } => name.clone(),
            Sel::Face { body, index, .. } => format!("{body} face {index}"),
            Sel::Edge { body, index, .. } => format!("{body} edge {index}"),
            Sel::Vertex { body, .. } => format!("{body} vertex"),
            Sel::Plane { name, .. } => name.clone(),
            Sel::Axis { name, .. } => name.clone(),
            Sel::ConstructionPoint { name, .. } => name.clone(),
            Sel::SketchPoint { id, .. } | Sel::ExternalSketchPoint { id, .. } | Sel::PlacedSketchPoint { id, .. } => format!("Point {id}"),
            Sel::Profile { sketch, index } => format!("Sketch {sketch} profile {index}"),
            _ => "Selected".into(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, PartialEq, Eq)]
enum IntentBindResult {
    Unmatched,
    Consumed,
    Refused(RefusalCode, String),
}

struct PendingIntent {
    intent: Intent,
}

/// Owned `ToolBody` host that translates a dialog's borrowed [`Field`] tree into an owned
/// `solidcraft-ui-intent` [`Node`] tree and optionally rebinds & consumes a single validated
/// [`Intent`] by full field ancestry.
pub struct OwnedToolBody<'r> {
    root_id: NodeId,
    fields_root_id: NodeId,
    picks_root_id: NodeId,
    ancestry: Vec<String>,
    nodes: Vec<Node>,
    pick_nodes: Vec<Node>,
    picks: Option<PickSlots>,
    pending: Option<PendingIntent>,
    bind_result: IntentBindResult,
    unsupported: Option<String>,
    revisions: &'r mut BTreeMap<NodeId, (ValueData, u64)>,
}

impl<'r> OwnedToolBody<'r> {
    fn new(pending: Option<Intent>, revisions: &'r mut BTreeMap<NodeId, (ValueData, u64)>) -> Result<Self, String> {
        let root_id = NodeId::new(TOOL_PANEL_MODULE).map_err(|e| e.to_string())?;
        let fields_root_id = root_id.child("fields").map_err(|e| e.to_string())?;
        let picks_root_id = root_id.child("picks").map_err(|e| e.to_string())?;
        Ok(Self {
            root_id,
            fields_root_id,
            picks_root_id,
            ancestry: Vec::new(),
            nodes: Vec::new(),
            pick_nodes: Vec::new(),
            picks: None,
            pending: pending.map(|intent| PendingIntent { intent }),
            bind_result: IntentBindResult::Unmatched,
            unsupported: None,
            revisions,
        })
    }

    fn record_unsupported(&mut self, detail: String) {
        if self.unsupported.is_none() {
            self.unsupported = Some(detail);
        }
    }

    fn current_field_id(&self, field_id: &str) -> Result<NodeId, String> {
        let mut id = self.fields_root_id.clone();
        for segment in &self.ancestry {
            id = id.child(segment).map_err(|e| format!("invalid ancestry segment `{segment}`: {e}"))?;
        }
        child_node_id(&id, field_id)
    }

    fn value_revision(&mut self, id: &NodeId, data: &ValueData) -> u64 {
        match self.revisions.get_mut(id) {
            Some((prev, rev)) if prev == data => *rev,
            Some((prev, rev)) => {
                *prev = data.clone();
                *rev = rev.saturating_add(1);
                *rev
            }
            None => {
                self.revisions.insert(id.clone(), (data.clone(), 1));
                1
            }
        }
    }

    fn take_matching_intent(&mut self, target: &NodeId) -> Option<Intent> {
        let matches = self.pending.as_ref().is_some_and(|p| &p.intent.node == target);
        if matches { self.pending.take().map(|p| p.intent) } else { None }
    }

    fn finish_bind(&mut self, result: IntentBindResult) {
        if matches!(self.bind_result, IntentBindResult::Unmatched) {
            self.bind_result = result;
        }
    }

    fn build_geometry_pick_group(
        &mut self,
        group_id: NodeId,
        label: &str,
        summary: String,
        filled: bool,
        clearable: bool,
        enabled: bool,
    ) -> Result<(Node, bool), String> {
        let summary_id = child_node_id(&group_id, "summary")?;
        let pick_id = child_node_id(&group_id, "pick")?;
        let clear_id = child_node_id(&group_id, "clear")?;

        if let Some(intent) = self.take_matching_intent(&pick_id) {
            let _ = intent;
            self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("viewport picking for `{label}` is unavailable in G0")));
        }

        let mut clear_clicked = false;
        if let Some(intent) = self.take_matching_intent(&clear_id) {
            if !enabled || !filled || !clearable {
                self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("clear for `{label}` is currently unavailable")));
            } else if matches!(intent.act, Act::Activate) {
                clear_clicked = true;
                self.finish_bind(IntentBindResult::Consumed);
            } else {
                self.finish_bind(IntentBindResult::Refused(RefusalCode::InvalidValue, format!("expected Activate intent for `{clear_id}`")));
            }
        }

        let actions_id = child_node_id(&group_id, "actions")?;
        let mut actions = vec![Node {
            id: pick_id,
            kind: NodeKind::Action(Action {
                label: Text::User("Pick in viewport".into()),
                icon: None,
                action: ActionRef::Ui(UiAction::Toggle),
                availability: Availability::Disabled(Text::User("Viewport picking is not enabled in G0".into())),
                checked: None,
                pressed: false,
                busy: false,
                help: Some(Text::User("Interactive 3D picking is deferred to T05/T09.".into())),
                shortcut: None,
            }),
            hints: Hints::default(),
        }];
        if filled && clearable {
            actions.push(Node {
                id: clear_id.clone(),
                kind: NodeKind::Action(Action {
                    label: Text::User("Clear".into()),
                    icon: None,
                    action: ActionRef::Ui(UiAction::Dismiss { node: clear_id }),
                    availability: if enabled { Availability::Enabled } else { Availability::Disabled(Text::User("Field is disabled".into())) },
                    checked: None,
                    pressed: false,
                    busy: false,
                    help: Some(Text::User(format!("Clear `{label}` selection"))),
                    shortcut: None,
                }),
                hints: Hints::default(),
            });
        }
        let children = vec![
            Node {
                id: summary_id,
                kind: NodeKind::Readout { label: Text::User(label.to_owned()), value: Text::User(summary) },
                hints: Hints::default(),
            },
            Node {
                id: actions_id,
                kind: NodeKind::ActionSet { purpose: ActionSetPurpose::Plain, label: None, children: actions, reorder: None },
                hints: Hints::default(),
            },
        ];

        Ok((
            Node { id: group_id, kind: NodeKind::Group { purpose: GroupPurpose::Section, label: None, children }, hints: Hints::default() },
            clear_clicked,
        ))
    }

    fn visit_fields<'a>(&mut self, fields: Vec<Field<'a>>) -> Vec<Node> {
        let mut out = Vec::new();
        for field in fields {
            if self.unsupported.is_some() {
                break;
            }
            if let Some(node) = self.visit_field(field) {
                out.push(node);
            }
        }
        out
    }

    fn visit_field<'a>(&mut self, field: Field<'a>) -> Option<Node> {
        let node_id = match self.current_field_id(field.id) {
            Ok(id) => id,
            Err(err) => {
                self.record_unsupported(err);
                return None;
            }
        };
        let availability =
            if field.enabled { Availability::Enabled } else { Availability::Disabled(Text::User("Control is currently unavailable".into())) };
        let help = field.help.filter(|h| !h.is_empty()).map(|h| Text::User(translate_label(h)));

        match field.element {
            Element::Expression { label, value, hint, .. } => {
                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("field `{node_id}` is disabled")));
                    } else {
                        match intent.act {
                            Act::Set(ValueData::Expression(next)) => {
                                if intent.phase != Phase::Cancel {
                                    *value = next;
                                }
                                self.finish_bind(IntentBindResult::Consumed);
                            }
                            _ => {
                                self.finish_bind(IntentBindResult::Refused(
                                    RefusalCode::InvalidValue,
                                    format!("field `{node_id}` expects an Expression value"),
                                ));
                            }
                        }
                    }
                }
                let data = ValueData::Expression(value.clone());
                let revision = self.value_revision(&node_id, &data);
                let field_help = help.or_else(|| (!hint.is_empty()).then(|| Text::User(translate_label(hint))));
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Value(ValueNode {
                        label: Some(Text::User(translate_label(label))),
                        ty: ValueType::Expression,
                        value: data,
                        revision,
                        availability,
                        commit: CommitPolicy::OnSubmit,
                        help: field_help,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Text { label, value, placeholder, changed } => {
                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("field `{node_id}` is disabled")));
                    } else {
                        match intent.act {
                            Act::Set(ValueData::Text(next)) => {
                                if intent.phase != Phase::Cancel {
                                    *value = next;
                                    if let Some(flag) = changed {
                                        *flag = true;
                                    }
                                }
                                self.finish_bind(IntentBindResult::Consumed);
                            }
                            _ => {
                                self.finish_bind(IntentBindResult::Refused(
                                    RefusalCode::InvalidValue,
                                    format!("field `{node_id}` expects a Text value"),
                                ));
                            }
                        }
                    }
                }
                let data = ValueData::Text(value.clone());
                let revision = self.value_revision(&node_id, &data);
                let field_help = help.or_else(|| (!placeholder.is_empty()).then(|| Text::User(translate_label(placeholder))));
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Value(ValueNode {
                        label: Some(Text::User(translate_label(label))),
                        ty: ValueType::Text,
                        value: data,
                        revision,
                        availability,
                        commit: CommitPolicy::OnSubmit,
                        help: field_help,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Choice { label, selected, options, targets, picked } => {
                let option_ids: Vec<String> = options
                    .iter()
                    .enumerate()
                    .map(|(idx, _)| {
                        targets
                            .and_then(|t| t.get(idx).copied())
                            .filter(|t| !t.trim().is_empty())
                            .map(encode_field_segment)
                            .unwrap_or_else(|| format!("opt_{idx}"))
                    })
                    .collect();

                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("choice `{node_id}` is disabled")));
                    } else {
                        match intent.act {
                            Act::Set(ValueData::Choice(picks)) if picks.len() == 1 => {
                                let wanted = &picks[0];
                                if let Some(idx) = option_ids.iter().position(|id| id == wanted) {
                                    *selected = idx;
                                    if let Some(flag) = picked {
                                        *flag = true;
                                    }
                                    self.finish_bind(IntentBindResult::Consumed);
                                } else {
                                    self.finish_bind(IntentBindResult::Refused(
                                        RefusalCode::InvalidValue,
                                        format!("choice `{node_id}` has no option `{wanted}`"),
                                    ));
                                }
                            }
                            _ => {
                                self.finish_bind(IntentBindResult::Refused(
                                    RefusalCode::InvalidValue,
                                    format!("choice `{node_id}` expects a single Choice option id"),
                                ));
                            }
                        }
                    }
                }

                let choice_options: Vec<ChoiceOption> = options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| ChoiceOption {
                        id: option_ids.get(idx).cloned().unwrap_or_else(|| format!("opt_{idx}")),
                        label: Text::User(translate_label(opt)),
                        icon: None,
                        availability: Availability::Enabled,
                    })
                    .collect();
                let current_id = option_ids.get(*selected).or_else(|| option_ids.first()).cloned();
                let data = ValueData::Choice(current_id.into_iter().collect());
                let revision = self.value_revision(&node_id, &data);
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Value(ValueNode {
                        label: Some(Text::User(translate_label(label))),
                        ty: ValueType::Choice { options: choice_options, cardinality: Cardinality::One },
                        value: data,
                        revision,
                        availability,
                        commit: CommitPolicy::OnChange,
                        help,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Binary { label, value, options } => {
                let option_ids = ["opt_0".to_owned(), "opt_1".to_owned()];
                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("binary choice `{node_id}` is disabled")));
                    } else {
                        match intent.act {
                            Act::Set(ValueData::Choice(picks)) if picks.len() == 1 => {
                                if let Some(idx) = option_ids.iter().position(|id| id == &picks[0]) {
                                    *value = idx == 1;
                                    self.finish_bind(IntentBindResult::Consumed);
                                } else {
                                    self.finish_bind(IntentBindResult::Refused(
                                        RefusalCode::InvalidValue,
                                        format!("binary choice `{node_id}` has no option `{}`", picks[0]),
                                    ));
                                }
                            }
                            _ => {
                                self.finish_bind(IntentBindResult::Refused(
                                    RefusalCode::InvalidValue,
                                    format!("binary choice `{node_id}` expects a Choice value"),
                                ));
                            }
                        }
                    }
                }
                let choice_options = vec![
                    ChoiceOption {
                        id: option_ids[0].clone(),
                        label: Text::User(translate_label(options[0])),
                        icon: None,
                        availability: Availability::Enabled,
                    },
                    ChoiceOption {
                        id: option_ids[1].clone(),
                        label: Text::User(translate_label(options[1])),
                        icon: None,
                        availability: Availability::Enabled,
                    },
                ];
                let data = ValueData::Choice(vec![option_ids[usize::from(*value)].clone()]);
                let revision = self.value_revision(&node_id, &data);
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Value(ValueNode {
                        label: Some(Text::User(translate_label(label))),
                        ty: ValueType::Choice { options: choice_options, cardinality: Cardinality::One },
                        value: data,
                        revision,
                        availability,
                        commit: CommitPolicy::OnChange,
                        help,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Toggle(label, value) => {
                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("toggle `{node_id}` is disabled")));
                    } else {
                        match intent.act {
                            Act::Set(ValueData::Bool(next)) => {
                                *value = next;
                                self.finish_bind(IntentBindResult::Consumed);
                            }
                            _ => {
                                self.finish_bind(IntentBindResult::Refused(
                                    RefusalCode::InvalidValue,
                                    format!("toggle `{node_id}` expects a Bool value"),
                                ));
                            }
                        }
                    }
                }
                let data = ValueData::Bool(*value);
                let revision = self.value_revision(&node_id, &data);
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Value(ValueNode {
                        label: Some(Text::User(translate_label(label))),
                        ty: ValueType::Bool,
                        value: data,
                        revision,
                        availability,
                        commit: CommitPolicy::OnChange,
                        help,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Action { label, enabled: action_enabled, clicked, .. } => {
                let effective_enabled = field.enabled && action_enabled;
                if let Some(intent) = self.take_matching_intent(&node_id) {
                    if !effective_enabled {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::DisabledControl, format!("action `{node_id}` is disabled")));
                    } else if matches!(intent.act, Act::Activate) {
                        *clicked = true;
                        self.finish_bind(IntentBindResult::Consumed);
                    } else {
                        self.finish_bind(IntentBindResult::Refused(RefusalCode::InvalidValue, format!("action `{node_id}` expects Activate")));
                    }
                }
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Action(Action {
                        label: Text::User(translate_label(label)),
                        icon: None,
                        action: ActionRef::Ui(UiAction::Toggle),
                        availability: if effective_enabled {
                            Availability::Enabled
                        } else {
                            Availability::Disabled(Text::User("Action is disabled".into()))
                        },
                        checked: None,
                        pressed: false,
                        busy: false,
                        help,
                        shortcut: None,
                    }),
                    hints: Hints::default(),
                })
            }
            Element::Hint(text) => Some(Node {
                id: node_id,
                kind: NodeKind::Text { role: TextRole::Hint, text: Text::User(translate_label(text)) },
                hints: Hints::default(),
            }),
            Element::Status(text, severity) => {
                let mapped = match severity {
                    ResultSeverity::Normal => Severity::Info,
                    ResultSeverity::Warning => Severity::Warning,
                    ResultSeverity::Error => Severity::Error,
                };
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Notice {
                        severity: mapped,
                        text: Text::User(translate_label(text)),
                        actions: Vec::new(),
                        lifetime: Lifetime::Persistent,
                    },
                    hints: Hints::default(),
                })
            }
            Element::Value(label, value) => Some(Node {
                id: node_id,
                kind: NodeKind::Readout { label: Text::User(translate_label(label)), value: Text::User(translate_label(value)) },
                hints: Hints::default(),
            }),
            Element::Section { label, children, .. } => {
                self.ancestry.push(encode_field_segment(field.id));
                let child_nodes = self.visit_fields(children);
                self.ancestry.pop();
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Group { purpose: GroupPurpose::Section, label: Some(Text::User(translate_label(label))), children: child_nodes },
                    hints: Hints::default(),
                })
            }
            Element::Accessory(Accessory::Removable { label, summary, tip, remove }) => {
                let summary_id = match child_node_id(&node_id, "summary") {
                    Ok(id) => id,
                    Err(err) => {
                        self.record_unsupported(err);
                        return None;
                    }
                };
                let remove_id = match child_node_id(&node_id, "remove") {
                    Ok(id) => id,
                    Err(err) => {
                        self.record_unsupported(err);
                        return None;
                    }
                };
                if let Some(intent) = self.take_matching_intent(&remove_id) {
                    if !field.enabled {
                        self.finish_bind(IntentBindResult::Refused(
                            RefusalCode::DisabledControl,
                            format!("removable accessory `{remove_id}` is disabled"),
                        ));
                    } else if matches!(intent.act, Act::Activate) {
                        *remove = true;
                        self.finish_bind(IntentBindResult::Consumed);
                    } else {
                        self.finish_bind(IntentBindResult::Refused(
                            RefusalCode::InvalidValue,
                            format!("removable accessory `{remove_id}` expects Activate"),
                        ));
                    }
                }
                Some(Node {
                    id: node_id,
                    kind: NodeKind::Group {
                        purpose: GroupPurpose::Section,
                        label: None,
                        children: vec![
                            Node {
                                id: summary_id,
                                kind: NodeKind::Readout { label: Text::User(translate_label(label)), value: Text::User(summary.to_owned()) },
                                hints: Hints::default(),
                            },
                            Node {
                                id: remove_id.clone(),
                                kind: NodeKind::Action(Action {
                                    label: Text::User("Remove".into()),
                                    icon: None,
                                    action: ActionRef::Ui(UiAction::Dismiss { node: remove_id }),
                                    availability,
                                    checked: None,
                                    pressed: false,
                                    busy: false,
                                    help: (!tip.is_empty()).then(|| Text::User(tip.to_owned())),
                                    shortcut: None,
                                }),
                                hints: Hints::default(),
                            },
                        ],
                    },
                    hints: Hints::default(),
                })
            }
            Element::Accessory(Accessory::GeometryPick(pick, outcome)) => self.visit_geometry_pick(node_id, pick, outcome, field.enabled),
            Element::Step { .. } => {
                self.record_unsupported(format!("unsupported Element::Step at `{node_id}`"));
                None
            }
            Element::Reference { .. } => {
                self.record_unsupported(format!("unsupported Element::Reference at `{node_id}`"));
                None
            }
            Element::Group { .. } => {
                self.record_unsupported(format!("unsupported Element::Group at `{node_id}`"));
                None
            }
            Element::Numeric(_) => {
                self.record_unsupported(format!("unsupported Element::Numeric at `{node_id}`"));
                None
            }
            Element::Content(_) => {
                self.record_unsupported(format!("unsupported Element::Content at `{node_id}`"));
                None
            }
            Element::Control(_) => {
                self.record_unsupported(format!("unsupported Element::Control at `{node_id}`"));
                None
            }
            Element::Accessory(_) => {
                self.record_unsupported(format!("unsupported Element::Accessory variant at `{node_id}`"));
                None
            }
        }
    }

    fn visit_geometry_pick(&mut self, node_id: NodeId, pick: &GeometryPick<'_>, outcome: &mut PickOutcome, enabled: bool) -> Option<Node> {
        outcome.shown = true;
        let label = translate_label(pick.label);
        let summary = if pick.filled { pick.prompt.to_owned() } else { "None".into() };
        match self.build_geometry_pick_group(node_id, &label, summary, pick.filled, pick.clearable, enabled && pick.available) {
            Ok((node, cleared)) => {
                if cleared {
                    outcome.clear = true;
                }
                Some(node)
            }
            Err(err) => {
                self.record_unsupported(err);
                None
            }
        }
    }

    fn finish_described(
        self,
        title: String,
        instance: InstanceEpoch,
        ok_label: &str,
        cancel_label: &str,
        applying: bool,
        error: Option<&str>,
    ) -> Result<Described, String> {
        if let Some(reason) = self.unsupported {
            return Err(reason);
        }
        let mut children = Vec::new();
        if !self.pick_nodes.is_empty() {
            children.push(Node {
                id: self.picks_root_id,
                kind: NodeKind::Group { purpose: GroupPurpose::Section, label: None, children: self.pick_nodes },
                hints: Hints::default(),
            });
        }
        if !self.nodes.is_empty() {
            children.push(Node {
                id: self.fields_root_id,
                kind: NodeKind::Group { purpose: GroupPurpose::Section, label: None, children: self.nodes },
                hints: Hints::default(),
            });
        }
        if let Some(err) = error {
            let err_id = self.root_id.child("error").map_err(|e| e.to_string())?;
            children.push(Node {
                id: err_id,
                kind: NodeKind::Notice {
                    severity: Severity::Error,
                    text: Text::User(err.to_owned()),
                    actions: Vec::new(),
                    lifetime: Lifetime::Persistent,
                },
                hints: Hints::default(),
            });
        }
        if applying {
            let progress_id = self.root_id.child("progress").map_err(|e| e.to_string())?;
            children.push(Node {
                id: progress_id,
                kind: NodeKind::Progress { label: Text::User("Computing…".into()), fraction: None },
                hints: Hints::default(),
            });
        }
        let actions_id = self.root_id.child("actions").map_err(|e| e.to_string())?;
        let ok_id = NodeId::new(OK_NODE_PATH).map_err(|e| e.to_string())?;
        let cancel_id = NodeId::new(CANCEL_NODE_PATH).map_err(|e| e.to_string())?;
        let mut action_nodes = Vec::new();
        if !ok_label.trim().is_empty() {
            action_nodes.push(Node {
                id: ok_id,
                kind: NodeKind::Action(Action {
                    label: Text::User(translate_label(ok_label)),
                    icon: None,
                    action: ActionRef::Ui(UiAction::Toggle),
                    availability: if applying { Availability::Disabled(Text::User("Applying…".into())) } else { Availability::Enabled },
                    checked: None,
                    pressed: false,
                    busy: applying,
                    help: None,
                    shortcut: Some("Enter".into()),
                }),
                hints: Hints { emphasis: Some(Emphasis::Accent), ..Default::default() },
            });
        }
        action_nodes.push(Node {
            id: cancel_id.clone(),
            kind: NodeKind::Action(Action {
                label: Text::User(translate_label(cancel_label)),
                icon: None,
                action: ActionRef::Ui(UiAction::Dismiss { node: cancel_id }),
                availability: Availability::Enabled,
                checked: None,
                pressed: false,
                busy: false,
                help: None,
                shortcut: Some("Esc".into()),
            }),
            hints: Hints::default(),
        });
        children.push(Node {
            id: actions_id,
            kind: NodeKind::ActionSet { purpose: ActionSetPurpose::Exit, label: None, children: action_nodes, reorder: None },
            hints: Hints::default(),
        });

        let root = Node {
            id: self.root_id,
            kind: NodeKind::Group { purpose: GroupPurpose::Section, label: Some(Text::User(title)), children },
            hints: Hints::default(),
        };
        if let Err(errors) = solidcraft_ui_intent::validate(&root) {
            let summary = errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
            return Err(format!("generated tool description failed ui-intent validation: {summary}"));
        }
        let module = ModuleId::new(TOOL_PANEL_MODULE).map_err(|e| e.to_string())?;
        Ok(Described { module, role: Role::ToolPanel, instance, root })
    }
}

impl ToolBody for OwnedToolBody<'_> {
    fn picks(&mut self, mut picks: Picks<'_>) {
        let range = picks.roles();
        let entries: Vec<(usize, String, String, bool)> = range
            .clone()
            .zip(picks.inputs().iter())
            .filter(|(_, inp)| !inp.follows_control)
            .map(|(role, inp)| (role, translate_label(inp.label), selection_summary(&inp.items), !inp.items.is_empty()))
            .collect();
        for (role, label, summary, filled) in entries {
            let role_id = match self.picks_root_id.child(&format!("role_{role}")) {
                Ok(id) => id,
                Err(err) => {
                    self.record_unsupported(err.to_string());
                    return;
                }
            };
            match self.build_geometry_pick_group(role_id, &label, summary, filled, true, true) {
                Ok((node, cleared)) => {
                    if cleared {
                        picks.clear(role);
                    }
                    self.pick_nodes.push(node);
                }
                Err(err) => {
                    self.record_unsupported(err);
                    return;
                }
            }
        }
    }

    fn fields(&mut self, fields: Vec<Field<'_>>) {
        let _ = self.show(fields);
    }

    fn show<'a>(&mut self, fields: impl IntoIterator<Item = Field<'a>>) -> bool {
        let mut owned = match self.picks.take() {
            Some(mut picks) => {
                let nodes = picks.present(fields, |fields| self.visit_fields(fields));
                self.picks = Some(picks);
                nodes
            }
            None => self.visit_fields(fields.into_iter().collect()),
        };
        self.nodes.append(&mut owned);
        false
    }

    fn hold_picks(&mut self, picks: PickSlots) -> Option<PickSlots> {
        self.picks = Some(picks);
        None
    }

    fn release_picks(&mut self) -> Option<PickSlots> {
        self.picks.take()
    }

    fn hide_picks(&mut self, labels: &[&'static str]) {
        if let Some(picks) = &mut self.picks {
            picks.hide(labels);
        }
    }

    fn shaft_figure(
        &mut self,
        target: &str,
        _preview: Option<&solidcraft_engine::cmd::SplinePreview>,
        _view: crate::tool_form::shaft_figure::View,
        _look: &crate::tool_form::shaft_figure::Look<'_>,
    ) {
        self.record_unsupported(format!("unsupported custom ToolBody::shaft_figure `{target}`"));
    }

    fn end_plate_preview(&mut self, _app: &mut SolveApp, _k: &mut crate::dialogs_end_plate::EndPlate) {
        self.record_unsupported("unsupported custom ToolBody::end_plate_preview".into());
    }

    fn gdt_fields(
        &mut self,
        _draft: &mut crate::drawing_workspace::gdt::Draft,
        _given: &crate::drawing_workspace::gdt::Given<'_>,
    ) -> Option<&'static str> {
        self.record_unsupported("unsupported custom ToolBody::gdt_fields".into());
        None
    }
}

/// Evaluate a standalone borrowed [`Field`] list through [`OwnedToolBody`] (used to prove unknown
/// control variants explicitly report unsupported instead of silently disappearing).
pub fn describe_fields_for_check<'a>(
    fields: impl IntoIterator<Item = Field<'a>>,
    instance_id: u64,
    pending: Option<Intent>,
) -> Result<(Described, bool), String> {
    let mut revisions = BTreeMap::new();
    let mut body = OwnedToolBody::new(pending, &mut revisions)?;
    body.show(fields);
    let consumed = matches!(body.bind_result, IntentBindResult::Consumed);
    let instance = InstanceEpoch { module: TOOL_PANEL_MODULE.into(), instance: instance_id };
    let described = body.finish_described("Check".into(), instance, "OK", "Cancel", false, None)?;
    Ok((described, consumed))
}

/// Effect emitted by `solidcraft-ui-intent::Runtime` during headless hosted stepping, paired with
/// its originating module and `InstanceEpoch` so timers/effects can be bound and retired cleanly.
#[derive(Clone, Debug, PartialEq)]
pub struct HostedUiEffect {
    pub module: ModuleId,
    pub instance: InstanceEpoch,
    pub effect: Effect,
}

/// Summary of one autonomous hosted background completion pass (`poll_background_work`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostedBackgroundStep {
    pub settled_outcome: Option<IntentOutcome>,
    pub state_changed: bool,
    pub still_busy: bool,
    pub needs_immediate_follow_up: bool,
    pub reaped_workers: usize,
    pub ui_effects: Vec<HostedUiEffect>,
}

struct HostedUiHost {
    instances: BTreeMap<ModuleId, InstanceEpoch>,
    effects: Vec<HostedUiEffect>,
}

impl HostedUiHost {
    fn from_frame(frame: &Frame) -> Self {
        let instances = frame.modules.iter().map(|m| (m.module.clone(), m.instance.clone())).collect();
        Self { instances, effects: Vec::new() }
    }

    fn into_effects(self) -> Vec<HostedUiEffect> {
        self.effects
    }
}

impl Host for HostedUiHost {
    fn caps(&self) -> HostCaps {
        use ActKind::*;
        HostCaps {
            inputs: BTreeSet::from([InputSource::Mouse, InputSource::Keyboard]),
            hover: true,
            pointer_precision: PointerPrecision::Fine,
            text_entry: TextEntry::Cheap,
            producible: BTreeSet::from([Activate, Set, Select, Pick, Move, Drop, Rename, Expand, Focus, Hover, Dismiss, Gesture, Canvas]),
            dimensions: Dimensions::Flat,
            screen: Screen::Desktop,
        }
    }

    fn present(&mut self, frame: &Frame, _sink: &IntentSink) {
        for module in &frame.modules {
            self.instances.insert(module.module.clone(), module.instance.clone());
        }
    }

    fn apply_effects(&mut self, effects: &[(ModuleId, Effect)]) {
        for (module, effect) in effects {
            let instance = self.instances.get(module).cloned().unwrap_or_else(|| InstanceEpoch { module: module.as_str().to_owned(), instance: 0 });
            self.effects.push(HostedUiEffect { module: module.clone(), instance, effect: effect.clone() });
        }
    }
}

/// Single-owner hosted controller wrapping [`SolveApp`] without window/GPU initialization.
pub struct HostedController {
    app: Box<SolveApp>,
    initial_revision: u64,
    snapshot_id: u64,
    scene_id: u64,
    cached_scene_key: Option<(u64, usize)>,
    cached_scene: ScenePayload,
    cached_total_volume_mm3: f64,
    cached_feature_count: usize,
    active_epoch: Option<u64>,
    retired_epochs: BTreeSet<u64>,
    field_revisions: BTreeMap<NodeId, (ValueData, u64)>,
    /// Explicit allowlist of `ui-intent` modules permitted to receive intents through the hosted
    /// module-intent route. Empty in M1/T03 production (no unrestricted desktop `search`/`catalog`
    /// dispatch); expanded only when a module passes hosted capability review or in test probes.
    allowed_ui_modules: BTreeSet<ModuleId>,
}

impl HostedController {
    /// Construct a hosted controller backed by [`SolveApp::new_hosted`].
    pub fn new(session: Session, config: HostedConfig) -> Self {
        Self::from_app(SolveApp::new_hosted(session, config))
    }

    /// Construct a hosted controller backed by [`SolveApp::try_new_hosted`], rejecting an in-process
    /// switch to a different import-cache root.
    pub fn try_new(session: Session, config: HostedConfig) -> Result<Self, String> {
        let app = SolveApp::try_new_hosted(session, config)?;
        Ok(Self::from_app(app))
    }

    fn from_app(app: SolveApp) -> Self {
        let mut controller = Self {
            app: Box::new(app),
            initial_revision: 0,
            snapshot_id: 0,
            scene_id: 0,
            cached_scene_key: None,
            cached_scene: ScenePayload::default(),
            cached_total_volume_mm3: 0.0,
            cached_feature_count: 0,
            active_epoch: None,
            retired_epochs: BTreeSet::new(),
            field_revisions: BTreeMap::new(),
            allowed_ui_modules: BTreeSet::new(),
        };
        let _ = controller.app.run("document.units", json!({ "units": "mm" }));
        controller.initial_revision = controller.app.session.revision;
        controller
    }

    /// Borrow the underlying hosted [`SolveApp`] (for verification assertions on native state).
    pub fn app(&self) -> &SolveApp {
        &self.app
    }

    /// Mutably borrow the underlying hosted [`SolveApp`] (for native fixture setup such as
    /// pre-populating a selection or preselected `at` placement).
    pub fn app_mut(&mut self) -> &mut SolveApp {
        &mut self.app
    }

    /// Whether a supported background computation (`Applying` or `PendingFeatureEdit`) is in flight.
    pub fn is_busy(&self) -> bool {
        self.app.applying.is_some() || self.app.pending_feature_edit.is_some()
    }

    /// Whether the owner loop should schedule an immediate follow-up poll so a ready or unseen
    /// `Applying` worker result cannot stall waiting for a future client request.
    pub fn needs_immediate_poll(&self) -> bool {
        self.app.applying.as_ref().is_some_and(dialogs::Applying::has_ready_or_unseen)
    }

    /// Active tool dialog epoch, if a tool dialog is currently open.
    pub fn active_tool_epoch(&self) -> Option<u64> {
        self.app.dialog.as_ref().map(|d| d.opened)
    }

    /// Whether a tool dialog is currently open.
    pub fn has_open_tool(&self) -> bool {
        self.app.dialog.is_some()
    }

    /// Authoritative committed session document identifier.
    pub fn document_id(&self) -> &str {
        &self.committed_session().document_id
    }

    /// Authoritative committed session numeric UID.
    pub fn document_uid(&self) -> u64 {
        self.committed_session().uid
    }

    /// Authoritative committed document revision.
    pub fn document_revision(&self) -> u64 {
        self.committed_session().revision
    }

    /// Whether the in-memory session has changes beyond its clean initial state.
    pub fn has_unsaved_changes(&self) -> bool {
        let session = self.committed_session();
        session.revision != self.initial_revision || !session.doc.features.is_empty()
    }

    /// Advance the hosted monotonic clock (seconds) used by `SolveApp` / `ui_runtime` timers.
    pub fn set_monotonic_now_secs(&mut self, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.app.now = secs;
        }
    }

    /// Reap any completed background worker thread handles owned by this controller.
    pub fn reap_finished_workers(&mut self) -> usize {
        self.app.reap_finished_workers()
    }

    /// Number of currently tracked live or un-reaped background worker threads.
    pub fn active_worker_count(&self) -> usize {
        self.app.tracked_worker_count()
    }

    /// Discard an idle, uncommitted tool draft during graceful shutdown through the shared Cancel
    /// helper. Refuses to cancel when active background computation is in flight (`is_busy()`).
    pub fn discard_idle_draft_for_shutdown(&mut self) -> bool {
        if self.is_busy() {
            return false;
        }
        let Some(epoch) = self.app.dialog.as_ref().map(|d| d.opened) else {
            return false;
        };
        self.retire_epoch(epoch);
        let _ = dialogs::step_open_dialog(&mut self.app, DialogStepInput { cancel: true, ..Default::default() });
        self.sync_epoch_tracking();
        self.reap_finished_workers();
        true
    }

    /// Drain queued `ui-intent::Runtime` intents headlessly and return emitted effects paired with
    /// their originating `(ModuleId, InstanceEpoch)`.
    pub fn step_ui_runtime(&mut self) -> Vec<HostedUiEffect> {
        let mut rt = std::mem::take(&mut self.app.ui_runtime);
        let frame = rt.describe_all(&self.app);
        let mut host = HostedUiHost::from_frame(&frame);
        let _ = rt.dispatch_presented(&mut self.app, &frame, &mut host);
        self.app.ui_runtime = rt;
        host.into_effects()
    }

    /// Inspect the current `InstanceEpoch` of a registered `ui-intent` module, if present.
    pub fn module_instance(&self, module: &ModuleId) -> Option<InstanceEpoch> {
        let frame = self.app.ui_runtime.describe_matching(&self.app, |id| id == module);
        frame.modules.into_iter().next().map(|m| m.instance)
    }

    /// Refresh a registered `ui-intent` module when its scheduled `Effect::WakeAfter` timer fires,
    /// returning `None` if the module is missing or its `InstanceEpoch` has changed (stale timer).
    pub fn refresh_ui_module_on_wakeup(&mut self, module: &ModuleId, expected: &InstanceEpoch) -> Option<Vec<HostedUiEffect>> {
        let current = self.module_instance(module)?;
        if &current != expected {
            return None;
        }
        // Re-describe the module against the updated monotonic clock and drain any queued intents.
        let _ = self.app.ui_runtime.describe_matching(&self.app, |id| id == module);
        Some(self.step_ui_runtime())
    }

    /// Process supported background worker completions (`PendingFeatureEdit` and off-thread
    /// `Applying`) and reap finished worker handles without requiring HTTP polling or painted frames.
    pub fn poll_background_work(&mut self) -> HostedBackgroundStep {
        let mut step = HostedBackgroundStep::default();
        let had_feature_edit = self.app.pending_feature_edit.is_some();
        let (feature_edit_pending, feature_edit_changed) = self.app.step_pending_feature_edit(false);
        if feature_edit_changed {
            step.state_changed = true;
            if had_feature_edit && !feature_edit_pending {
                self.sync_epoch_tracking();
                step.settled_outcome = Some(match self.describe_open_tool() {
                    ToolPresentation::Supported { .. } => IntentOutcome::Updated,
                    ToolPresentation::Unsupported { reason, .. } => IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message: reason },
                    ToolPresentation::None => IntentOutcome::Refused {
                        code: RefusalCode::NoActiveTool,
                        message: self
                            .app
                            .status
                            .as_ref()
                            .map(|(msg, _, _)| msg.clone())
                            .unwrap_or_else(|| "feature edit preparation did not open a dialog".into()),
                    },
                });
            }
        }

        if self.app.applying.is_some() {
            let prev_epoch = self.app.dialog.as_ref().map(|d| d.opened);
            if let Some(outcome) = dialogs::step_open_dialog(&mut self.app, DialogStepInput::default()) {
                if self.app.dialog.is_none()
                    && let Some(epoch) = prev_epoch
                {
                    self.retire_epoch(epoch);
                }
                self.sync_epoch_tracking();
                if outcome.applied {
                    step.state_changed = true;
                    step.settled_outcome = Some(IntentOutcome::Applied);
                } else if let Some(message) = outcome.refused_error {
                    step.state_changed = true;
                    step.settled_outcome = Some(IntentOutcome::Refused { code: RefusalCode::ApplyRefused, message });
                } else if outcome.cancelled {
                    step.state_changed = true;
                    step.settled_outcome = Some(IntentOutcome::Cancelled);
                } else if !outcome.applying {
                    step.state_changed = true;
                    step.settled_outcome = Some(IntentOutcome::Updated);
                }
            }
        }

        step.ui_effects = self.step_ui_runtime();
        step.reaped_workers = self.reap_finished_workers();
        step.still_busy = self.is_busy();
        step.needs_immediate_follow_up = self.needs_immediate_poll();
        step
    }

    /// Post a `ui-intent` into `ui_runtime` after enforcing the hosted module capability allowlist
    /// and verifying that the target node belongs to that same module.
    ///
    /// Unsupported desktop modules (such as `search` or `catalog`) are refused *before* touching
    /// `ui_runtime`, document state, history, active tool drafts, or epochs.
    pub fn post_ui_runtime_intent(&mut self, intent: Intent) -> Result<Vec<HostedUiEffect>, String> {
        let module_id = ModuleId::new(intent.instance.module.clone())
            .map_err(|_| format!("unsupported hosted ui module `{}`: invalid module identifier", intent.instance.module))?;
        if !self.allowed_ui_modules.contains(&module_id) {
            return Err(format!("unsupported hosted ui module `{}`: outside accepted hosted capability surface", module_id.as_str()));
        }
        let node_module = intent.node.as_str().split('/').next().unwrap_or("");
        if node_module != module_id.as_str() {
            return Err(format!("unsupported hosted ui intent node `{}`: does not belong to allowed module `{}`", intent.node, module_id.as_str()));
        }
        self.app.ui_runtime.post().post(intent).map_err(|e| format!("{e:?}"))?;
        Ok(self.step_ui_runtime())
    }

    /// Tests: attach a deterministic hook executed inside the off-thread `Applying` worker.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_apply_hook(&mut self, hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
        self.app.hosted_apply_hook = hook;
    }

    /// Tests: inspect the active off-thread `Applying` progress handle to assert non-cancellation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn applying_progress(&self) -> Option<std::sync::Arc<solidcraft_engine::doc::progress::Progress>> {
        self.app.applying.as_ref().map(|job| std::sync::Arc::clone(&job.progress))
    }

    /// Tests: register a `ui-intent::Module<SolveApp>` on the hosted controller's `ui_runtime` and
    /// allowlist it for `post_ui_runtime_intent`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn register_ui_module(&mut self, module: Box<dyn solidcraft_ui_intent::Module<SolveApp>>) {
        self.allowed_ui_modules.insert(module.id().clone());
        self.app.ui_runtime.register(module);
    }

    /// Capture the current authoritative [`ProofSnapshot`] without mutating committed model state.
    pub fn snapshot(&mut self) -> ProofSnapshot {
        self.sync_scene_cache();
        let tool = self.describe_open_tool();
        self.snapshot_id = self.snapshot_id.saturating_add(1);
        let committed_session = self.committed_session();
        let document_revision = committed_session.revision;
        let can_undo = !committed_session.undo.is_empty();
        let can_redo = !committed_session.redo.is_empty();
        let body_count = self.cached_scene.bodies.len();
        let (status, error) = match &self.app.status {
            Some((msg, _, true)) => (None, Some(msg.clone())),
            Some((msg, _, false)) => (Some(msg.clone()), None),
            None => (None, None),
        };
        let dialog_error = self.app.dialog.as_ref().and_then(|d| d.error.clone());
        ProofSnapshot {
            snapshot_id: self.snapshot_id,
            document_revision,
            tool,
            scene: self.cached_scene.clone(),
            can_undo,
            can_redo,
            feature_count: self.cached_feature_count,
            body_count,
            total_volume_mm3: self.cached_total_volume_mm3,
            applying: self.is_busy(),
            status,
            error: dialog_error.or(error),
        }
    }

    /// Handle one owned [`ProofIntentRequest`] and return its outcome with the settled snapshot.
    pub fn handle_request(&mut self, request: ProofIntentRequest) -> ProofIntentReply {
        let outcome = match request.action {
            ProofAction::OpenTool { command } => self.handle_open_tool(&command),
            ProofAction::EditFeature { feature_id } => self.handle_edit_feature(feature_id),
            ProofAction::Undo => self.handle_history("edit.undo", RefusalCode::NothingToUndo),
            ProofAction::Redo => self.handle_history("edit.redo", RefusalCode::NothingToRedo),
            ProofAction::Tick => self.handle_tick(),
            ProofAction::UiIntent { intent } => self.handle_ui_intent(intent),
        };
        let snapshot = self.snapshot();
        ProofIntentReply { outcome, snapshot }
    }

    /// Run one explicit completion/tick pass on the active dialog without painted egui frames.
    pub fn tick(&mut self) -> ProofIntentReply {
        self.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::Tick })
    }

    fn committed_session(&self) -> &Session {
        if self.app.dialog.as_ref().is_some_and(|d| d.editing.is_some())
            && let Some(state) = &self.app.editing_state
        {
            return &state.original;
        }
        &self.app.session
    }

    fn retire_epoch(&mut self, epoch: u64) {
        self.retired_epochs.insert(epoch);
        if self.active_epoch == Some(epoch) {
            self.active_epoch = None;
            self.field_revisions.clear();
        }
    }

    fn sync_epoch_tracking(&mut self) {
        let current = self.app.dialog.as_ref().map(|d| d.opened);
        if current != self.active_epoch {
            if let Some(prev) = self.active_epoch {
                self.retired_epochs.insert(prev);
            }
            self.active_epoch = current;
            self.field_revisions.clear();
        }
    }

    fn handle_open_tool(&mut self, command: &str) -> IntentOutcome {
        if self.is_busy() {
            return IntentOutcome::Refused { code: RefusalCode::Busy, message: "an apply operation is in progress".into() };
        }
        // Validate the G0 command allowlist before retiring any active epoch, disturbing any open
        // draft, or invoking the native desktop command dispatcher (`SolveApp::start` falls
        // through to immediate mutating commands such as `file.new` or `edit.undo`).
        if !is_supported_open_command(command) {
            return IntentOutcome::Refused {
                code: RefusalCode::UnsupportedTool,
                message: format!("command `{command}` is not supported in the G0 remote proof"),
            };
        }
        if let Some(prev) = self.app.dialog.as_ref().map(|d| d.opened) {
            self.retire_epoch(prev);
        }
        self.app.start(command);
        self.sync_epoch_tracking();
        if self.app.dialog.is_none() {
            return IntentOutcome::Refused {
                code: RefusalCode::UnsupportedTool,
                message: format!("command `{command}` did not open an interactive tool dialog"),
            };
        }
        match self.describe_open_tool() {
            ToolPresentation::Supported { .. } => IntentOutcome::Updated,
            ToolPresentation::Unsupported { reason, .. } => IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message: reason },
            ToolPresentation::None => {
                IntentOutcome::Refused { code: RefusalCode::NoActiveTool, message: format!("command `{command}` did not leave an active dialog") }
            }
        }
    }

    fn handle_edit_feature(&mut self, feature_id: u64) -> IntentOutcome {
        if self.is_busy() {
            return IntentOutcome::Refused { code: RefusalCode::Busy, message: "an apply operation is in progress".into() };
        }
        // Validate existence and supported feature kind against the committed document before
        // retiring any active epoch, disturbing any open draft, or calling `SolveApp::edit_feature`
        // (which can enter sketch editing or other non-dialog modes immediately).
        let Some(feature) = self.committed_session().doc.feature(feature_id) else {
            return IntentOutcome::Refused { code: RefusalCode::UnknownFeature, message: format!("no timeline feature with id {feature_id}") };
        };
        if !is_supported_edit_feature_kind(&feature.kind) {
            return IntentOutcome::Refused {
                code: RefusalCode::UnsupportedTool,
                message: format!("editing feature {feature_id} (`{}`) is not supported in the G0 remote proof", feature.name),
            };
        }
        if let Some(prev) = self.app.dialog.as_ref().map(|d| d.opened) {
            self.retire_epoch(prev);
        }
        self.app.edit_feature(feature_id);
        self.sync_epoch_tracking();
        if self.app.pending_feature_edit.is_some() {
            return IntentOutcome::Pending;
        }
        if self.app.dialog.is_none() {
            return IntentOutcome::Refused {
                code: RefusalCode::UnsupportedTool,
                message: format!("feature {feature_id} did not open a dialog editor"),
            };
        }
        match self.describe_open_tool() {
            ToolPresentation::Supported { .. } => IntentOutcome::Updated,
            ToolPresentation::Unsupported { reason, .. } => IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message: reason },
            ToolPresentation::None => {
                IntentOutcome::Refused { code: RefusalCode::NoActiveTool, message: format!("feature {feature_id} did not open a dialog editor") }
            }
        }
    }

    fn handle_history(&mut self, command: &str, empty_code: RefusalCode) -> IntentOutcome {
        if self.app.dialog.is_some() || self.is_busy() {
            return IntentOutcome::Refused {
                code: RefusalCode::Busy,
                message: "finish_or_cancel_tool: apply or cancel the active tool before undo/redo".into(),
            };
        }
        match self.app.run(command, json!({})) {
            Ok(_) => IntentOutcome::Applied,
            Err(message) => IntentOutcome::Refused { code: empty_code, message },
        }
    }

    fn handle_tick(&mut self) -> IntentOutcome {
        let step = self.poll_background_work();
        if let Some(outcome) = step.settled_outcome {
            return outcome;
        }
        if step.still_busy { IntentOutcome::Pending } else { IntentOutcome::Updated }
    }

    fn handle_ui_intent(&mut self, intent: Intent) -> IntentOutcome {
        self.sync_epoch_tracking();
        let Some(current_epoch) = self.app.dialog.as_ref().map(|d| d.opened) else {
            let code = if intent.instance.module == TOOL_PANEL_MODULE && self.retired_epochs.contains(&intent.instance.instance) {
                RefusalCode::StaleToolEpoch
            } else {
                RefusalCode::NoActiveTool
            };
            return IntentOutcome::Refused {
                code,
                message: format!("no active tool for intent `{}` (epoch {})", intent.node, intent.instance.instance),
            };
        };
        if intent.instance.module != TOOL_PANEL_MODULE || intent.instance.instance != current_epoch {
            return IntentOutcome::Refused {
                code: RefusalCode::StaleToolEpoch,
                message: format!(
                    "stale tool epoch `{}:{}` (active `{TOOL_PANEL_MODULE}:{current_epoch}`)",
                    intent.instance.module, intent.instance.instance
                ),
            };
        }

        if intent.node.as_str() == CANCEL_NODE_PATH {
            if !matches!(intent.act, Act::Activate) {
                return IntentOutcome::Refused { code: RefusalCode::InvalidValue, message: "Cancel action expects Activate".into() };
            }
            if self.is_busy() {
                return IntentOutcome::Refused {
                    code: RefusalCode::Busy,
                    message: "cannot cancel while a running computation is in flight (cancel_running_operation is false)".into(),
                };
            }
            self.retire_epoch(current_epoch);
            let _ = dialogs::step_open_dialog(&mut self.app, DialogStepInput { cancel: true, ..Default::default() });
            self.sync_epoch_tracking();
            return IntentOutcome::Cancelled;
        }

        if intent.node.as_str() == OK_NODE_PATH {
            if !matches!(intent.act, Act::Activate) {
                return IntentOutcome::Refused { code: RefusalCode::InvalidValue, message: "OK action expects Activate".into() };
            }
            if self.is_busy() {
                return IntentOutcome::Refused { code: RefusalCode::Busy, message: "apply is already in progress".into() };
            }
            if let ToolPresentation::Unsupported { reason, .. } = self.describe_open_tool() {
                return IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message: reason };
            }
            let Some(outcome) = dialogs::step_open_dialog(&mut self.app, DialogStepInput { ok: true, ..Default::default() }) else {
                return IntentOutcome::Refused { code: RefusalCode::NoActiveTool, message: "tool closed before apply".into() };
            };
            if self.app.dialog.is_none() {
                self.retire_epoch(current_epoch);
            }
            self.sync_epoch_tracking();
            self.reap_finished_workers();
            return if outcome.applied {
                IntentOutcome::Applied
            } else if outcome.applying {
                IntentOutcome::Pending
            } else if let Some(message) = outcome.refused_error {
                IntentOutcome::Refused { code: RefusalCode::ApplyRefused, message }
            } else {
                IntentOutcome::Updated
            };
        }

        if self.is_busy() {
            return IntentOutcome::Refused { code: RefusalCode::Busy, message: "cannot edit fields while apply is computing".into() };
        }

        let Some(mut d) = self.app.dialog.take() else {
            return IntentOutcome::Refused { code: RefusalCode::NoActiveTool, message: "no active tool".into() };
        };
        dialogs::targets::sync(&self.app.session, &mut d);
        d.sync_thread(&self.app.session);
        d.sync_material(&self.app.session);

        let result = match OwnedToolBody::new(Some(intent), &mut self.field_revisions) {
            Ok(mut body) => {
                let _ = dialogs::tool_body::describe(&mut self.app, &mut d, &mut body);
                if let Some(reason) = body.unsupported {
                    IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message: reason }
                } else {
                    match body.bind_result {
                        IntentBindResult::Consumed => {
                            dialogs::targets::sync(&self.app.session, &mut d);
                            let _ = dialogs::refresh_refusal(&self.app, &mut d);
                            IntentOutcome::Updated
                        }
                        IntentBindResult::Refused(code, message) => IntentOutcome::Refused { code, message },
                        IntentBindResult::Unmatched => IntentOutcome::Refused {
                            code: RefusalCode::UnknownControl,
                            message: "no matching control in active tool snapshot".into(),
                        },
                    }
                }
            }
            Err(message) => IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, message },
        };
        self.app.dialog = Some(d);
        result
    }

    fn describe_open_tool(&mut self) -> ToolPresentation {
        self.sync_epoch_tracking();
        let Some(mut d) = self.app.dialog.take() else {
            return ToolPresentation::None;
        };
        dialogs::targets::sync(&self.app.session, &mut d);
        d.sync_thread(&self.app.session);
        d.sync_material(&self.app.session);
        let _ = dialogs::refresh_refusal(&self.app, &mut d);

        let command = dialogs::dialog_command_id(&d.kind).unwrap_or("tool").to_owned();
        let title = dialogs::dialog_heading(&d);
        let (raw_ok, close_label) = dialogs::action_labels(&d.kind);
        let ok_label =
            if d.editing.is_none() && !d.extra.contains_key("pattern") && dialogs::dialog_repeatable(&d) && raw_ok == "OK" { "OK" } else { raw_ok };
        let instance = InstanceEpoch { module: TOOL_PANEL_MODULE.into(), instance: d.opened };
        let applying = self.app.applying.is_some();
        let error = d.error.clone();

        let presentation = match OwnedToolBody::new(None, &mut self.field_revisions) {
            Ok(mut body) => {
                let _ = dialogs::tool_body::describe(&mut self.app, &mut d, &mut body);
                match body.finish_described(title, instance, ok_label, close_label, applying, error.as_deref()) {
                    Ok(described) => ToolPresentation::Supported { command, described: Box::new(described) },
                    Err(reason) => ToolPresentation::Unsupported { command, reason },
                }
            }
            Err(reason) => ToolPresentation::Unsupported { command, reason },
        };
        self.app.dialog = Some(d);
        presentation
    }

    fn sync_scene_cache(&mut self) {
        if self.app.pending_feature_edit.is_some() {
            // Keep the last coherent scene while off-thread feature-edit preparation runs so
            // `snapshot()` neither synchronously evaluates the stale model on the owner thread nor
            // mutates `self.app.session` out from under `PendingFeatureEdit::source`.
            return;
        }
        let editing_pinned = self.app.dialog.as_ref().is_some_and(|d| d.editing.is_some()) && self.app.editing_state.is_some();
        let (revision, feature_count) = {
            let session = self.committed_session();
            (session.revision, session.doc.features.len())
        };
        let key = (revision, usize::from(editing_pinned));
        if self.cached_scene_key == Some(key) {
            return;
        }

        let (inspect_value, world) = if editing_pinned {
            let Some(state) = self.app.editing_state.as_ref() else {
                return;
            };
            let mut copy = state.original.scratch();
            let inspect = copy.execute("document.inspect", &json!({ "measure": true })).ok();
            let world = state.original.world_state().ok();
            (inspect, world)
        } else {
            let mut copy = self.app.session.scratch();
            let inspect = copy.execute("document.inspect", &json!({ "measure": true })).ok();
            let world = copy.world_state().ok();
            (inspect, world)
        };

        let mut volumes: BTreeMap<String, f64> = BTreeMap::new();
        let mut bounds_min: Option<[f64; 3]> = None;
        let mut bounds_max: Option<[f64; 3]> = None;
        let mut total_volume_mm3 = 0.0;

        if let Some(ref inspected) = inspect_value
            && let Some(bodies) = inspected.get("bodies").and_then(Value::as_array)
        {
            for entry in bodies {
                if entry.get("visible").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                if let (Some(name), Some(vol)) = (entry.get("name").and_then(Value::as_str), entry.get("volume_mm3").and_then(Value::as_f64))
                    && vol.is_finite()
                {
                    volumes.insert(name.to_owned(), vol);
                    total_volume_mm3 += vol;
                }
                if let Some(bbox) = entry.get("bbox")
                    && let (Some(min), Some(max)) = (read_point3(bbox.get("min")), read_point3(bbox.get("max")))
                {
                    bounds_min = Some(match bounds_min {
                        Some(cur) => [cur[0].min(min[0]), cur[1].min(min[1]), cur[2].min(min[2])],
                        None => min,
                    });
                    bounds_max = Some(match bounds_max {
                        Some(cur) => [cur[0].max(max[0]), cur[1].max(max[1]), cur[2].max(max[2])],
                        None => max,
                    });
                }
            }
        }

        let mut bodies = Vec::new();
        if let Some(state) = world {
            for body in &state.bodies {
                if self.committed_session().doc.visibility.hidden_bodies.contains(&body.name) {
                    continue;
                }
                // Zero-GPU CPU display meshing (`ModelBody::mesh`).
                let mesh = (*body.mesh()).clone();
                let closed = body.is_closed();
                bodies.push(DisplayBody {
                    name: body.name.clone(),
                    mesh,
                    color: DEFAULT_BODY_COLOR,
                    closed,
                    volume_mm3: volumes.get(&body.name).copied(),
                });
            }
        }

        self.scene_id = self.scene_id.saturating_add(1);
        let scene = ScenePayload { scene_id: self.scene_id, bodies, bounds_min, bounds_max };
        if scene.validate().is_ok() {
            self.cached_scene = scene;
            self.cached_total_volume_mm3 = total_volume_mm3;
            self.cached_feature_count = feature_count;
            self.cached_scene_key = Some(key);
        }
    }
}

fn read_point3(v: Option<&Value>) -> Option<[f64; 3]> {
    let arr = v?.as_array()?;
    let x = arr.first()?.as_f64()?;
    let y = arr.get(1)?.as_f64()?;
    let z = arr.get(2)?.as_f64()?;
    (x.is_finite() && y.is_finite() && z.is_finite()).then_some([x, y, z])
}

#[cfg(test)]
mod tests {
    use super::*;
    use cad_values::Vec3;
    use solidcraft_ui_intent::form::{Field, Numeric};
    use std::time::Duration;

    fn find_node<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
        if node.id.as_str() == id {
            return Some(node);
        }
        let children: &[Node] = match &node.kind {
            NodeKind::Group { children, .. }
            | NodeKind::FocusScope { children }
            | NodeKind::Modal { children, .. }
            | NodeKind::ActionSet { children, .. }
            | NodeKind::Menu { children, .. } => children,
            _ => &[],
        };
        for child in children {
            if let Some(found) = find_node(child, id) {
                return Some(found);
            }
        }
        None
    }

    fn set_expr(controller: &mut HostedController, epoch: InstanceEpoch, field: &str, expr: &str) -> ProofIntentReply {
        let node = field_node_id(&[], field).unwrap();
        controller.handle_request(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node, instance: epoch, act: Act::Set(ValueData::Expression(expr.into())), phase: Phase::Commit },
            },
        })
    }

    fn activate(controller: &mut HostedController, epoch: InstanceEpoch, path: &str) -> ProofIntentReply {
        controller.handle_request(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node: NodeId::new(path).unwrap(), instance: epoch, act: Act::Activate, phase: Phase::Commit },
            },
        })
    }

    #[test]
    fn hosted_constructor_avoids_render_worker_and_ambient_forms_env() {
        let controller = HostedController::new(Session::default(), HostedConfig::default());
        assert!(!controller.app().has_render_job_host(), "hosted controller must not spawn a render job host");
        assert!(!controller.app().forms_prototype_active(), "hosted controller must not activate forms prototype");
        assert!(controller.app().apply_off_thread.is_none(), "default hosted config keeps apply_off_thread explicit");
    }

    #[test]
    fn box_owned_roundtrip_invalid_draft_apply_edit_cancel_stale_epoch_undo_and_cpu_mesh() {
        let mut controller = HostedController::new(Session::default(), HostedConfig::default());

        // 1. Open real Box tool and inspect owned ui-intent description.
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        assert_eq!(opened.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { command, described } = &opened.snapshot.tool else {
            panic!("expected Supported Box presentation, got {:?}", opened.snapshot.tool);
        };
        assert_eq!(command, "solid.box");
        let epoch1 = described.instance.clone();
        assert!(find_node(&described.root, "tool_panel/fields/length").is_some());
        assert!(find_node(&described.root, "tool_panel/fields/width").is_some());
        assert!(find_node(&described.root, "tool_panel/fields/height").is_some());
        assert!(find_node(&described.root, "tool_panel/fields/pr_place").is_some());
        assert!(find_node(&described.root, "tool_panel/fields/pr_op").is_some());
        assert!(find_node(&described.root, "tool_panel/picks/role_0/summary").is_some());
        let Some(Node { kind: NodeKind::Action(pick_action), .. }) = find_node(&described.root, "tool_panel/picks/role_0/pick") else {
            panic!("expected disabled pick action for Point role");
        };
        assert!(matches!(pick_action.availability, Availability::Disabled(_)));
        assert!(find_node(&described.root, "tool_panel/picks/role_0/clear").is_none(), "empty Point role has no Clear button");

        // 2. Set length=20, width=10, and an invalid intermediate height="20 +".
        let rev_before = opened.snapshot.document_revision;
        assert_eq!(set_expr(&mut controller, epoch1.clone(), "length", "20").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, epoch1.clone(), "width", "10").outcome, IntentOutcome::Updated);
        let invalid_edit = set_expr(&mut controller, epoch1.clone(), "height", "20 +");
        assert_eq!(invalid_edit.outcome, IntentOutcome::Updated);
        // Invalid draft text must remain editable in the described form.
        if let ToolPresentation::Supported { described, .. } = &invalid_edit.snapshot.tool {
            let Some(Node { kind: NodeKind::Value(v), .. }) = find_node(&described.root, "tool_panel/fields/height") else {
                panic!("missing height field");
            };
            assert_eq!(v.value, ValueData::Expression("20 +".into()));
        } else {
            panic!("expected Supported presentation");
        }
        // Canonical Apply refuses without mutating committed document identity, history, revision, or bodies.
        let doc_before_refusal = std::sync::Arc::clone(&controller.app().session.doc);
        let undo_before_refusal = controller.app().session.undo.len();
        let redo_before_refusal = controller.app().session.redo.len();
        let refused = activate(&mut controller, epoch1.clone(), OK_NODE_PATH);
        assert!(matches!(refused.outcome, IntentOutcome::Refused { code: RefusalCode::ApplyRefused, .. }), "{:?}", refused.outcome);
        assert!(std::sync::Arc::ptr_eq(&doc_before_refusal, &controller.app().session.doc), "invalid Apply must not mutate Session::doc");
        assert_eq!(controller.app().session.undo.len(), undo_before_refusal);
        assert_eq!(controller.app().session.redo.len(), redo_before_refusal);
        assert_eq!(refused.snapshot.document_revision, rev_before);
        assert_eq!(refused.snapshot.body_count, 0);
        assert!(refused.snapshot.error.is_some());
        // Draft text stays intact after refusal so the user can fix it.
        if let ToolPresentation::Supported { described, .. } = &refused.snapshot.tool {
            let Some(Node { kind: NodeKind::Value(v), .. }) = find_node(&described.root, "tool_panel/fields/height") else {
                panic!("missing height field after refusal");
            };
            assert_eq!(v.value, ValueData::Expression("20 +".into()));
        } else {
            panic!("dialog must stay open after refusal");
        }

        // 3. Fix height to "5" and Apply -> 20 x 10 x 5 mm = 1,000 mm^3 + CPU mesh!
        let fixed = set_expr(&mut controller, epoch1.clone(), "height", "5");
        assert_eq!(fixed.outcome, IntentOutcome::Updated);
        let applied = activate(&mut controller, epoch1.clone(), OK_NODE_PATH);
        assert_eq!(applied.outcome, IntentOutcome::Applied);
        assert!(matches!(applied.snapshot.tool, ToolPresentation::None));
        assert_eq!(applied.snapshot.body_count, 1);
        assert!((applied.snapshot.total_volume_mm3 - 1000.0).abs() < 1e-3, "got {}", applied.snapshot.total_volume_mm3);
        assert_eq!(applied.snapshot.scene.bodies.len(), 1);
        assert!(!applied.snapshot.scene.bodies[0].mesh.triangles.is_empty());
        assert_eq!(applied.snapshot.scene.bounds_min, Some([0.0, 0.0, 0.0]));
        assert_eq!(applied.snapshot.scene.bounds_max, Some([20.0, 10.0, 5.0]));
        assert_mesh_extrema(&applied.snapshot.scene.bodies[0].mesh, [0.0, 0.0, 0.0], [20.0, 10.0, 5.0]);
        applied.snapshot.scene.validate().unwrap();

        // 4. Stale intent from the closed/completed Box epoch is rejected.
        let stale_after_apply = set_expr(&mut controller, epoch1, "height", "99");
        assert!(
            matches!(stale_after_apply.outcome, IntentOutcome::Refused { code: RefusalCode::StaleToolEpoch, .. }),
            "{:?}",
            stale_after_apply.outcome
        );

        // 5. Reopen Box1 for edit, change height to "10", Apply -> 2,000 mm^3!
        let feature_id = controller.app().session.doc.features[0].id;
        let reopen = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id } });
        assert_eq!(reopen.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { described: edit_desc, .. } = &reopen.snapshot.tool else {
            panic!("expected Supported edit presentation");
        };
        // While editing, committed scene remains 1,000 mm^3 (not wiped by rolled-back marker).
        assert_eq!(reopen.snapshot.body_count, 1);
        assert!((reopen.snapshot.total_volume_mm3 - 1000.0).abs() < 1e-3);
        let epoch2 = edit_desc.instance.clone();
        assert_eq!(set_expr(&mut controller, epoch2.clone(), "height", "10").outcome, IntentOutcome::Updated);
        let edited = activate(&mut controller, epoch2, OK_NODE_PATH);
        assert_eq!(edited.outcome, IntentOutcome::Applied);
        assert!((edited.snapshot.total_volume_mm3 - 2000.0).abs() < 1e-3, "got {}", edited.snapshot.total_volume_mm3);
        assert_eq!(edited.snapshot.scene.bounds_max, Some([20.0, 10.0, 10.0]));
        assert_mesh_extrema(&edited.snapshot.scene.bodies[0].mesh, [0.0, 0.0, 0.0], [20.0, 10.0, 10.0]);

        // 6. Reopen Box1 again, change height to "40", then Cancel -> stays 2,000 mm^3 and rejects cancelled epoch!
        let reopen2 = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id } });
        let ToolPresentation::Supported { described: cancel_desc, .. } = &reopen2.snapshot.tool else {
            panic!("expected Supported presentation");
        };
        let epoch3 = cancel_desc.instance.clone();
        assert_eq!(set_expr(&mut controller, epoch3.clone(), "height", "40").outcome, IntentOutcome::Updated);
        // Undo is refused while a tool draft is open (C06).
        let undo_blocked = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::Undo });
        assert!(matches!(undo_blocked.outcome, IntentOutcome::Refused { code: RefusalCode::Busy, .. }));
        let cancelled = activate(&mut controller, epoch3.clone(), CANCEL_NODE_PATH);
        assert_eq!(cancelled.outcome, IntentOutcome::Cancelled);
        assert!(matches!(cancelled.snapshot.tool, ToolPresentation::None));
        assert!((cancelled.snapshot.total_volume_mm3 - 2000.0).abs() < 1e-3);

        // Late intent targeting the cancelled tool's epoch must be explicitly refused.
        let late_cancelled = activate(&mut controller, epoch3, OK_NODE_PATH);
        assert!(matches!(late_cancelled.outcome, IntentOutcome::Refused { code: RefusalCode::StaleToolEpoch, .. }), "{:?}", late_cancelled.outcome);

        // 7. Undo restores 1,000 mm^3; Redo restores 2,000 mm^3.
        let undone = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::Undo });
        assert_eq!(undone.outcome, IntentOutcome::Applied);
        assert!((undone.snapshot.total_volume_mm3 - 1000.0).abs() < 1e-3);
        assert_eq!(undone.snapshot.scene.bounds_max, Some([20.0, 10.0, 5.0]));

        let redone = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::Redo });
        assert_eq!(redone.outcome, IntentOutcome::Applied);
        assert!((redone.snapshot.total_volume_mm3 - 2000.0).abs() < 1e-3);
        assert_eq!(redone.snapshot.scene.bounds_max, Some([20.0, 10.0, 10.0]));
    }

    #[test]
    fn off_thread_apply_settles_through_hosted_tick_without_painted_frames() {
        let mut controller =
            HostedController::new(Session::default(), HostedConfig { apply_off_thread: Some(Duration::ZERO), import_cache_dir: None, wake: None });
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Supported");
        };
        let epoch = described.instance;
        assert_eq!(set_expr(&mut controller, epoch.clone(), "length", "20").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, epoch.clone(), "width", "10").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, epoch.clone(), "height", "5").outcome, IntentOutcome::Updated);

        let submitted = activate(&mut controller, epoch, OK_NODE_PATH);
        assert!(matches!(submitted.outcome, IntentOutcome::Pending | IntentOutcome::Applied));
        let mut final_reply = submitted;
        for _ in 0..200 {
            if !final_reply.snapshot.applying {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            final_reply = controller.tick();
        }
        assert!(!final_reply.snapshot.applying, "off-thread apply must settle via hosted tick");
        assert!(matches!(final_reply.snapshot.tool, ToolPresentation::None));
        assert_eq!(final_reply.snapshot.body_count, 1);
        assert!((final_reply.snapshot.total_volume_mm3 - 1000.0).abs() < 1e-3);
    }

    #[test]
    fn point_clear_and_removable_position_preserve_distinct_native_semantics() {
        let mut controller = HostedController::new(Session::default(), HostedConfig::default());
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Supported");
        };
        let epoch = described.instance;

        // Exercise 1: native Point pick populates coordinates; Picks::clear clears the role without resetting coordinates.
        {
            let app = controller.app_mut();
            let d = app.dialog.as_mut().unwrap();
            let sel = Sel::Vertex { body: "RefBody".into(), point: Vec3::new(3.0, 4.0, 5.0) };
            d.pick(&app.session, sel);
        }
        let with_pick = controller.snapshot();
        let ToolPresentation::Supported { described: pick_desc, .. } = &with_pick.tool else {
            panic!("expected Supported");
        };
        assert!(find_node(&pick_desc.root, "tool_panel/picks/role_0/clear").is_some());
        let cleared = activate(&mut controller, epoch.clone(), "tool_panel/picks/role_0/clear");
        assert_eq!(cleared.outcome, IntentOutcome::Updated);
        assert!(controller.app().dialog.as_ref().unwrap().inputs[0].items.is_empty(), "Point role must be cleared");
        assert_eq!(
            controller.app().dialog.as_ref().unwrap().extra.get("corner"),
            Some(&json!(["3 mm", "4 mm", "5 mm"])),
            "Picks::clear must not reset placement coordinates"
        );

        // Exercise 2: preselected `at: Some(...)` emits Accessory::Removable("position"), and removing it clears `at` and reveals placement fields.
        {
            let d = controller.app_mut().dialog.as_mut().unwrap();
            if let crate::dialogs::Kind::Primitive { at, .. } = &mut d.kind {
                *at = Some((Vec3::new(10.0, 20.0, 30.0), None));
            }
        }
        let with_at = controller.snapshot();
        let ToolPresentation::Supported { described: at_desc, .. } = &with_at.tool else {
            panic!("expected Supported");
        };
        assert!(find_node(&at_desc.root, "tool_panel/fields/position/remove").is_some());
        assert!(find_node(&at_desc.root, "tool_panel/fields/pr_place").is_none(), "pr_place hidden while `at` is set");
        let removed = activate(&mut controller, epoch, "tool_panel/fields/position/remove");
        assert_eq!(removed.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { described: after_remove, .. } = &removed.snapshot.tool else {
            panic!("expected Supported");
        };
        assert!(find_node(&after_remove.root, "tool_panel/fields/position/remove").is_none());
        assert!(find_node(&after_remove.root, "tool_panel/fields/pr_place").is_some(), "removing position reveals placement fields");
        if let crate::dialogs::Kind::Primitive { at, .. } = &controller.app().dialog.as_ref().unwrap().kind {
            assert!(at.is_none());
        } else {
            panic!("expected Primitive box");
        }
    }

    #[test]
    fn unknown_control_variant_marks_tool_explicitly_unsupported() {
        let mut angle = 45.0_f64;
        let result = describe_fields_for_check([Field::numeric("unsupported_num", Numeric::Continuous("Angle", &mut angle, 0.0..=180.0))], 1, None);
        assert!(result.is_err(), "unknown Numeric variant must make tool explicitly unsupported rather than silently disappearing");
        let reason = result.unwrap_err();
        assert!(reason.contains("unsupported Element::Numeric"), "got {reason}");
    }

    #[test]
    fn ancestry_disambiguates_same_local_field_ids_and_consumes_intent_once() {
        let mut outer_val = "10".to_owned();
        let mut inner_val = "20".to_owned();
        let mut clicked_count = 0usize;
        let mut clicked = false;
        let target_inner = field_node_id(&["group_a"], "size").unwrap();
        let intent = Intent {
            node: target_inner.clone(),
            instance: InstanceEpoch { module: TOOL_PANEL_MODULE.into(), instance: 5 },
            act: Act::Set(ValueData::Expression("33".into())),
            phase: Phase::Commit,
        };
        let (described, consumed) = describe_fields_for_check(
            [
                Field::expr("size", "Outer Size", &mut outer_val, ""),
                Field::section("group_a", "Group A", true, vec![Field::expr("size", "Inner Size", &mut inner_val, "")]),
                Field::action("go", "Go", true, &mut clicked),
            ],
            5,
            Some(intent),
        )
        .unwrap();
        assert!(consumed);
        assert_eq!(outer_val, "10", "sibling at root ancestry must stay untouched");
        assert_eq!(inner_val, "33", "nested field under full ancestry must be updated");
        assert!(find_node(&described.root, "tool_panel/fields/size").is_some());
        assert!(find_node(&described.root, target_inner.as_str()).is_some());

        // Single consumption: a matching action intent fires once across two sibling visits.
        let action_intent = Intent {
            node: field_node_id(&[], "go").unwrap(),
            instance: InstanceEpoch { module: TOOL_PANEL_MODULE.into(), instance: 5 },
            act: Act::Activate,
            phase: Phase::Commit,
        };
        let mut revisions = BTreeMap::new();
        let mut body = OwnedToolBody::new(Some(action_intent), &mut revisions).unwrap();
        let mut c1 = false;
        body.show([Field::action("go", "Go", true, &mut c1)]);
        if c1 {
            clicked_count += 1;
        }
        let mut c2 = false;
        body.show([Field::action("go", "Go", true, &mut c2)]);
        if c2 {
            clicked_count += 1;
        }
        assert_eq!(clicked_count, 1, "each intent must be consumed at most once");
    }

    #[test]
    fn dependent_fields_settle_on_placement_and_operation_changes() {
        let mut controller = HostedController::new(Session::default(), HostedConfig::default());
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Supported");
        };
        let epoch = described.instance;
        assert!(find_node(&described.root, &field_node_id(&[], "corner_X").unwrap().to_string()).is_some());
        assert!(find_node(&described.root, &field_node_id(&[], "center_X").unwrap().to_string()).is_none());

        // Switch Placement from Corner (opt_0) -> Center (opt_1).
        let to_center = controller.handle_request(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent {
                    node: field_node_id(&[], "pr_place").unwrap(),
                    instance: epoch.clone(),
                    act: Act::Set(ValueData::Choice(vec!["opt_1".into()])),
                    phase: Phase::Commit,
                },
            },
        });
        assert_eq!(to_center.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { described: center_desc, .. } = &to_center.snapshot.tool else {
            panic!("expected Supported");
        };
        assert!(find_node(&center_desc.root, &field_node_id(&[], "center_X").unwrap().to_string()).is_some());
        assert!(find_node(&center_desc.root, &field_node_id(&[], "corner_X").unwrap().to_string()).is_none());

        // Switch Operation from New Body (opt_0) -> New Component (opt_4), revealing component_name.
        let to_component = controller.handle_request(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent {
                    node: field_node_id(&[], "pr_op").unwrap(),
                    instance: epoch,
                    act: Act::Set(ValueData::Choice(vec!["opt_4".into()])),
                    phase: Phase::Commit,
                },
            },
        });
        assert_eq!(to_component.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { described: comp_desc, .. } = &to_component.snapshot.tool else {
            panic!("expected Supported");
        };
        assert!(find_node(&comp_desc.root, &field_node_id(&[], "component_name").unwrap().to_string()).is_some());
    }

    fn assert_mesh_extrema(mesh: &solidcraft_engine::geom::Mesh, expected_min: [f64; 3], expected_max: [f64; 3]) {
        assert!(!mesh.positions.is_empty(), "CPU mesh must contain vertex positions");
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for p in &mesh.positions {
            let coords = [p.x, p.y, p.z];
            for axis in 0..3 {
                min[axis] = min[axis].min(coords[axis]);
                max[axis] = max[axis].max(coords[axis]);
            }
        }
        for axis in 0..3 {
            assert!((min[axis] - expected_min[axis]).abs() < 1e-6, "mesh min axis {axis}: got {}, expected {}", min[axis], expected_min[axis]);
            assert!((max[axis] - expected_max[axis]).abs() < 1e-6, "mesh max axis {axis}: got {}, expected {}", max[axis], expected_max[axis]);
        }
    }

    #[test]
    fn real_dialog_with_unknown_control_variant_reports_unsupported_and_refuses_apply() {
        let mut controller = HostedController::new(Session::default(), HostedConfig::default());
        // Seed the native Hole dialog directly without exposing arbitrary command dispatch through OpenTool.
        controller.app_mut().start("solid.hole");
        let snap = controller.snapshot();
        assert!(
            matches!(snap.tool, ToolPresentation::Unsupported { ref command, .. } if command == "solid.hole"),
            "expected ToolPresentation::Unsupported, got {:?}",
            snap.tool
        );
        let epoch = InstanceEpoch { module: TOOL_PANEL_MODULE.into(), instance: controller.app().dialog.as_ref().unwrap().opened };
        let apply = activate(&mut controller, epoch.clone(), OK_NODE_PATH);
        assert!(matches!(apply.outcome, IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, .. }));
        // Cancel still works cleanly on an unsupported dialog.
        let cancelled = activate(&mut controller, epoch, CANCEL_NODE_PATH);
        assert_eq!(cancelled.outcome, IntentOutcome::Cancelled);
        assert!(matches!(cancelled.snapshot.tool, ToolPresentation::None));
    }

    #[test]
    fn unsupported_open_tool_and_edit_feature_refuse_before_dispatch_preserving_state() {
        let mut controller = HostedController::new(Session::default(), HostedConfig::default());

        // 1. Seed a committed 20x10x5 Box, edit it to 20x10x10 (creating non-empty undo history),
        //    and add a real Sketch feature natively so the document holds an unsupported feature kind.
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Supported Box");
        };
        let ep1 = described.instance;
        assert_eq!(set_expr(&mut controller, ep1.clone(), "length", "20").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, ep1.clone(), "width", "10").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, ep1.clone(), "height", "5").outcome, IntentOutcome::Updated);
        assert_eq!(activate(&mut controller, ep1, OK_NODE_PATH).outcome, IntentOutcome::Applied);

        let box_fid = controller.app().session.doc.features[0].id;
        let reopen = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id: box_fid } });
        let ToolPresentation::Supported { described: edit_desc, .. } = reopen.snapshot.tool else {
            panic!("expected Supported Box edit");
        };
        let ep2 = edit_desc.instance;
        assert_eq!(set_expr(&mut controller, ep2.clone(), "height", "10").outcome, IntentOutcome::Updated);
        assert_eq!(activate(&mut controller, ep2, OK_NODE_PATH).outcome, IntentOutcome::Applied);

        let sketch_fid = controller.app_mut().run("sketch.create", json!({ "plane": "XY" })).unwrap()["sketch"].as_u64().unwrap();
        controller.app_mut().run("sketch.finish", json!({})).unwrap();
        assert!(controller.app().session.active_sketch.is_none());

        let baseline = controller.snapshot();
        assert_eq!(baseline.body_count, 1);
        assert!((baseline.total_volume_mm3 - 2000.0).abs() < 1e-3);
        let doc_ptr = std::sync::Arc::clone(&controller.app().session.doc);
        let rev = controller.app().session.revision;
        let undo_len = controller.app().session.undo.len();
        let redo_len = controller.app().session.redo.len();
        let feature_count = controller.app().session.doc.features.len();
        assert!(undo_len >= 2, "expected non-empty undo history");

        // 2. Mutating non-dialog command (`file.new`), history alias (`edit.undo`), and unsupported
        //    feature kind (`Sketch`) must all refuse BEFORE native dispatch while preserving doc/history.
        for (label, action) in [
            ("file.new", ProofAction::OpenTool { command: "file.new".into() }),
            ("edit.undo alias", ProofAction::OpenTool { command: "edit.undo".into() }),
            ("solid.hole", ProofAction::OpenTool { command: "solid.hole".into() }),
            ("sketch edit", ProofAction::EditFeature { feature_id: sketch_fid }),
        ] {
            let reply = controller.handle_request(ProofIntentRequest { snapshot_id: None, action });
            assert!(
                matches!(reply.outcome, IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, .. }),
                "{label}: expected UnsupportedTool, got {:?}",
                reply.outcome
            );
            assert!(std::sync::Arc::ptr_eq(&doc_ptr, &controller.app().session.doc), "{label}: mutated Session::doc");
            assert_eq!(controller.app().session.revision, rev, "{label}: changed revision");
            assert_eq!(controller.app().session.undo.len(), undo_len, "{label}: mutated undo history");
            assert_eq!(controller.app().session.redo.len(), redo_len, "{label}: mutated redo history");
            assert_eq!(controller.app().session.doc.features.len(), feature_count, "{label}: changed features");
            assert!(controller.app().session.active_sketch.is_none(), "{label}: entered sketch mode");
            assert!(controller.app().dialog.is_none(), "{label}: opened a dialog");
            assert!((reply.snapshot.total_volume_mm3 - 2000.0).abs() < 1e-3, "{label}: changed volume");
        }

        // 3. While an active Box draft is open, unsupported OpenTool and EditFeature requests must
        //    refuse without replacing the draft, retiring its epoch, or mutating committed state.
        let draft_open =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described: draft_desc, .. } = draft_open.snapshot.tool else {
            panic!("expected Supported Box draft");
        };
        let draft_epoch = draft_desc.instance;
        assert_eq!(set_expr(&mut controller, draft_epoch.clone(), "height", "42").outcome, IntentOutcome::Updated);

        let doc_during_draft = std::sync::Arc::clone(&controller.app().session.doc);
        let rev_during_draft = controller.app().session.revision;
        let undo_during_draft = controller.app().session.undo.len();
        let redo_during_draft = controller.app().session.redo.len();

        for (label, action) in [
            ("file.new during draft", ProofAction::OpenTool { command: "file.new".into() }),
            ("edit.undo during draft", ProofAction::OpenTool { command: "edit.undo".into() }),
            ("solid.hole during draft", ProofAction::OpenTool { command: "solid.hole".into() }),
            ("sketch edit during draft", ProofAction::EditFeature { feature_id: sketch_fid }),
        ] {
            let reply = controller.handle_request(ProofIntentRequest { snapshot_id: None, action });
            assert!(
                matches!(reply.outcome, IntentOutcome::Refused { code: RefusalCode::UnsupportedTool, .. }),
                "{label}: expected UnsupportedTool, got {:?}",
                reply.outcome
            );
            assert!(std::sync::Arc::ptr_eq(&doc_during_draft, &controller.app().session.doc), "{label}: mutated Session::doc");
            assert_eq!(controller.app().session.revision, rev_during_draft, "{label}: changed revision");
            assert_eq!(controller.app().session.undo.len(), undo_during_draft, "{label}: mutated undo history");
            assert_eq!(controller.app().session.redo.len(), redo_during_draft, "{label}: mutated redo history");
            assert!(controller.app().session.active_sketch.is_none(), "{label}: entered sketch mode");
            let ToolPresentation::Supported { described: still_open, .. } = &reply.snapshot.tool else {
                panic!("{label}: active Box draft was lost");
            };
            assert_eq!(still_open.instance, draft_epoch, "{label}: active epoch was retired or replaced");
            let Some(Node { kind: NodeKind::Value(h), .. }) = find_node(&still_open.root, "tool_panel/fields/height") else {
                panic!("{label}: missing height field in preserved draft");
            };
            assert_eq!(h.value, ValueData::Expression("42".into()), "{label}: active draft value changed");
        }

        // Confirm the preserved epoch is still live and accepts subsequent edits.
        let follow_up = set_expr(&mut controller, draft_epoch.clone(), "height", "7");
        assert_eq!(follow_up.outcome, IntentOutcome::Updated);
        let ToolPresentation::Supported { described: updated_draft, .. } = &follow_up.snapshot.tool else {
            panic!("expected Supported draft after follow-up edit");
        };
        assert_eq!(updated_draft.instance, draft_epoch);
        let Some(Node { kind: NodeKind::Value(h), .. }) = find_node(&updated_draft.root, "tool_panel/fields/height") else {
            panic!("missing height field");
        };
        assert_eq!(h.value, ValueData::Expression("7".into()));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_apply_worker_propagates_vfs_scope_wakes_and_does_not_cancel_on_hosted_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};

        let root = std::env::temp_dir().join(format!("solidcraft-hosted-vfs-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("solidcraft-hosted-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let outside_probe = outside.join("escape.sc");

        let (scope, rejected) = solidcraft_engine::io::vfs::PathScope::new_strict([canonical_root.clone()]).unwrap();
        assert!(rejected.is_empty());
        let scope = scope.with_follow_open_design(false);

        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        let (entered_tx, entered_rx) = mpsc::channel::<(bool, bool)>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let entered_tx = Arc::new(Mutex::new(entered_tx));

        solidcraft_engine::io::vfs::scoped(Some(scope), || {
            let mut controller = HostedController::new(
                Session::default(),
                HostedConfig {
                    apply_off_thread: Some(Duration::ZERO),
                    import_cache_dir: None,
                    wake: Some(Arc::new(move || {
                        woke_flag.store(true, Ordering::SeqCst);
                    })),
                },
            );
            let inside_probe = canonical_root.join("allowed.sc");
            controller.set_apply_hook(Some(Arc::new(move || {
                let inside_ok = solidcraft_engine::io::vfs::check(&inside_probe.to_string_lossy()).is_ok();
                let outside_refused = solidcraft_engine::io::vfs::check(&outside_probe.to_string_lossy()).is_err();
                if let Ok(tx) = entered_tx.lock() {
                    let _ = tx.send((inside_ok, outside_refused));
                }
                if let Ok(rx) = release_rx.lock() {
                    let _ = rx.recv();
                }
            })));

            let opened =
                controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
            let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
                panic!("expected Supported Box");
            };
            let epoch = described.instance;
            assert_eq!(set_expr(&mut controller, epoch.clone(), "length", "20").outcome, IntentOutcome::Updated);
            assert_eq!(set_expr(&mut controller, epoch.clone(), "width", "10").outcome, IntentOutcome::Updated);
            assert_eq!(set_expr(&mut controller, epoch.clone(), "height", "5").outcome, IntentOutcome::Updated);

            let submitted = activate(&mut controller, epoch.clone(), OK_NODE_PATH);
            assert_eq!(submitted.outcome, IntentOutcome::Pending);
            assert!(controller.is_busy());
            assert_eq!(controller.active_worker_count(), 1);

            let (inside_ok, outside_refused) = entered_rx.recv_timeout(Duration::from_secs(5)).expect("apply worker entered hook");
            assert!(inside_ok, "apply worker must allow paths inside hosted PathScope");
            assert!(outside_refused, "apply worker must inherit PathScope and refuse paths outside workspace");

            let progress = controller.applying_progress().expect("active applying progress");
            assert!(!progress.is_cancelled());

            // Cancel while computing is refused in hosted mode (`cancel_running_operation: false`).
            let cancel_busy = activate(&mut controller, epoch, CANCEL_NODE_PATH);
            assert!(matches!(cancel_busy.outcome, IntentOutcome::Refused { code: RefusalCode::Busy, .. }));
            assert!(!progress.is_cancelled(), "refused cancel must not cancel progress");
            assert!(!controller.discard_idle_draft_for_shutdown(), "shutdown draft discard must not run while busy");

            release_tx.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !woke.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(woke.load(Ordering::SeqCst), "apply worker completion must invoke hosted wake callback");

            let step = controller.poll_background_work();
            assert_eq!(step.settled_outcome, Some(IntentOutcome::Applied));
            assert!(!step.still_busy);
            assert_eq!(step.reaped_workers, 1);
            assert_eq!(controller.active_worker_count(), 0);
            assert!(!progress.is_cancelled(), "hosted completion must not call progress.cancel() on drop");
            let snap = controller.snapshot();
            assert_eq!(snap.body_count, 1);
            assert!((snap.total_volume_mm3 - 1000.0).abs() < 1e-3);
        });

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_pending_feature_edit_settles_headlessly_and_reaps_worker() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        let mut controller = HostedController::new(
            Session::default(),
            HostedConfig {
                apply_off_thread: Some(Duration::ZERO),
                import_cache_dir: None,
                wake: Some(Arc::new(move || {
                    woke_flag.store(true, Ordering::SeqCst);
                })),
            },
        );
        // Create an earlier sketch, finish it, create a Box after it, then reopen the earlier
        // sketch (`sketch.edit` rolls the timeline marker) so `edit_feature(box_id)` deterministically
        // launches the asynchronous `prepare_feature_edit` worker thread.
        let sketch_id = controller.app_mut().run("sketch.create", json!({ "plane": "XY" })).unwrap()["sketch"].as_u64().unwrap();
        controller.app_mut().run("sketch.rectangle.two_point", json!({ "p0": [0, 0], "p1": [5, 5] })).unwrap();
        controller.app_mut().run("sketch.finish", json!({})).unwrap();
        let box_id = controller.app_mut().run("solid.box", json!({ "length": "20 mm", "width": "10 mm", "height": "5 mm" })).unwrap()["feature"]
            .as_u64()
            .unwrap();
        controller.app_mut().run("sketch.edit", json!({ "sketch": sketch_id })).unwrap();

        let reply = controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id: box_id } });
        assert_eq!(reply.outcome, IntentOutcome::Pending, "editing feature after rolled sketch must enter pending_feature_edit worker");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !woke.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(woke.load(Ordering::SeqCst), "feature_edit worker must invoke hosted wake callback");
        let step = controller.poll_background_work();
        assert!(!step.still_busy);
        assert_eq!(step.reaped_workers, 1);
        assert_eq!(controller.active_worker_count(), 0);
        let snap = controller.snapshot();
        assert!(
            matches!(snap.tool, ToolPresentation::Supported { ref command, .. } if command == "solid.box"),
            "expected Supported Box dialog after pending_feature_edit settled; step={step:?}, snap.tool={:?}, snap.error={:?}",
            snap.tool,
            snap.error
        );
        assert!(controller.discard_idle_draft_for_shutdown(), "idle draft discards cleanly on shutdown");
        assert!(!controller.has_open_tool());
    }

    #[test]
    fn module_intent_route_refuses_typed_search_and_catalog_activation_preserving_state() {
        fn collect_action_ids(node: &Node, out: &mut Vec<NodeId>) {
            if matches!(node.kind, NodeKind::Action(_)) {
                out.push(node.id.clone());
            }
            match &node.kind {
                NodeKind::Group { children, .. }
                | NodeKind::FocusScope { children }
                | NodeKind::Modal { children, .. }
                | NodeKind::ActionSet { children, .. }
                | NodeKind::Menu { children, .. } => {
                    for child in children {
                        collect_action_ids(child, out);
                    }
                }
                NodeKind::Feed { entries } => {
                    for entry in entries {
                        collect_action_ids(entry, out);
                    }
                }
                NodeKind::Notice { actions, .. } => {
                    for action in actions {
                        collect_action_ids(action, out);
                    }
                }
                NodeKind::Collection(collection) => {
                    for action in &collection.selection_actions {
                        collect_action_ids(action, out);
                    }
                    for row in &collection.window.rows {
                        for action in &row.actions {
                            collect_action_ids(action, out);
                        }
                    }
                }
                NodeKind::Canvas { fallback, .. } => collect_action_ids(fallback, out),
                _ => {}
            }
        }

        let mut controller = HostedController::new(Session::default(), HostedConfig::default());

        // Commit a 20x10x5 Box (1000 mm^3), then open a second Box draft with height="7" so we
        // verify zero mutation to document, revision, history, open tool draft, or tool epoch.
        let opened =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Supported Box");
        };
        let ep1 = described.instance;
        assert_eq!(set_expr(&mut controller, ep1.clone(), "length", "20").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, ep1.clone(), "width", "10").outcome, IntentOutcome::Updated);
        assert_eq!(set_expr(&mut controller, ep1.clone(), "height", "5").outcome, IntentOutcome::Updated);
        assert_eq!(activate(&mut controller, ep1, OK_NODE_PATH).outcome, IntentOutcome::Applied);

        let draft =
            controller.handle_request(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
        let ToolPresentation::Supported { described: draft_desc, .. } = draft.snapshot.tool else {
            panic!("expected second Box draft");
        };
        let draft_epoch = draft_desc.instance;
        assert_eq!(set_expr(&mut controller, draft_epoch.clone(), "height", "7").outcome, IntentOutcome::Updated);

        // Layer 1: hosted constructor does not register unrestricted desktop search/catalog modules.
        assert!(controller.module_instance(&ModuleId::new("search").unwrap()).is_none());
        assert!(controller.module_instance(&ModuleId::new("catalog").unwrap()).is_none());

        // Discover real activatable `search` (typed `file.new {}`) and `catalog` nodes from the
        // desktop module runtime so the test targets genuine desktop execution paths.
        let mut scratch_desktop = SolveApp::new(Session::default(), crate::Services::default());
        scratch_desktop.ui.palette_open = true;
        scratch_desktop.sbox.set_query("file.new {}".into());
        let desktop_frame = crate::modules::runtime().describe_all(&scratch_desktop);
        let mut typed_search_node: Option<NodeId> = None;
        let mut catalog_action_nodes: Vec<NodeId> = Vec::new();
        for m in &desktop_frame.modules {
            let mut ids = Vec::new();
            collect_action_ids(&m.root, &mut ids);
            if m.module.as_str() == "search" {
                typed_search_node = ids.into_iter().find(|id| id.as_str().starts_with("search/results/typed:file.new:"));
            } else if m.module.as_str() == "catalog" {
                catalog_action_nodes = ids;
            }
        }
        let typed_search_node = typed_search_node.expect("desktop search module must describe typed file.new node");
        assert!(!catalog_action_nodes.is_empty(), "desktop catalog module must describe activatable command nodes");
        let catalog_probe_nodes: Vec<NodeId> = catalog_action_nodes
            .iter()
            .filter(|id| id.as_str().contains("file_new") || id.as_str().contains("solid_hole") || id.as_str().contains("solid_box"))
            .cloned()
            .chain(catalog_action_nodes.iter().take(2).cloned())
            .take(4)
            .collect();

        let before_doc = std::sync::Arc::clone(&controller.app().session.doc);
        let before_rev = controller.document_revision();
        let before_undo = controller.app().session.undo.len();
        let before_redo = controller.app().session.redo.len();
        let before_epoch = controller.active_tool_epoch();

        // Exercise both the default hosted runtime AND defense-in-depth with desktop modules loaded
        // into `ui_runtime` directly (verifying the capability gate refuses before dispatch).
        for with_desktop_modules in [false, true] {
            if with_desktop_modules {
                controller.app_mut().ui_runtime = crate::modules::runtime();
            }

            let search_query = Intent {
                node: NodeId::new("search/query").unwrap(),
                instance: InstanceEpoch { module: "search".into(), instance: 0 },
                act: Act::Set(ValueData::Search("file.new {}".into())),
                phase: Phase::Commit,
            };
            assert!(
                controller.post_ui_runtime_intent(search_query).is_err(),
                "search query must be refused (desktop_modules={with_desktop_modules})"
            );

            let search_run = Intent {
                node: typed_search_node.clone(),
                instance: InstanceEpoch { module: "search".into(), instance: 0 },
                act: Act::Activate,
                phase: Phase::Commit,
            };
            assert!(
                controller.post_ui_runtime_intent(search_run).is_err(),
                "typed search command execution must be refused (desktop_modules={with_desktop_modules})"
            );

            for cat_node in &catalog_probe_nodes {
                let cat_intent = Intent {
                    node: cat_node.clone(),
                    instance: InstanceEpoch { module: "catalog".into(), instance: 0 },
                    act: Act::Activate,
                    phase: Phase::Commit,
                };
                assert!(
                    controller.post_ui_runtime_intent(cat_intent).is_err(),
                    "catalog activation `{cat_node}` must be refused (desktop_modules={with_desktop_modules})"
                );
            }

            assert!(std::sync::Arc::ptr_eq(&controller.app().session.doc, &before_doc), "document must stay identical");
            assert_eq!(controller.document_revision(), before_rev);
            assert_eq!(controller.app().session.undo.len(), before_undo);
            assert_eq!(controller.app().session.redo.len(), before_redo);
            assert_eq!(controller.active_tool_epoch(), before_epoch);
            assert!(!controller.app().ui.palette_open, "command search palette must not open");
        }

        // Open Box draft remains intact and editable after all refused module intents.
        let snap = controller.snapshot();
        assert_eq!(snap.body_count, 1);
        assert!((snap.total_volume_mm3 - 1000.0).abs() < 1e-3);
        let ToolPresentation::Supported { described: after_draft, .. } = snap.tool else {
            panic!("active Box draft must remain open");
        };
        assert_eq!(after_draft.instance, draft_epoch);
        let Some(Node { kind: NodeKind::Value(h), .. }) = find_node(&after_draft.root, "tool_panel/fields/height") else {
            panic!("missing height field");
        };
        assert_eq!(h.value, ValueData::Expression("7".into()));
    }
}
