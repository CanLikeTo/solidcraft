//! Toolkit-free, owned envelopes shared by the native hosted controller and the thin browser host.
//!
//! Reuses `solidcraft-ui-intent` (`Described`, `Intent`, `InstanceEpoch`, `Phase`) and neutral
//! `cad-mesh::Mesh` payloads without duplicating semantic UI or geometry schemas.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use cad_mesh::{Mesh, MeshBufferLimits};
use serde::{Deserialize, Serialize};
use solidcraft_ui_intent::{Described, Intent};

pub mod wire;

#[cfg(test)]
mod wire_tests;

/// Conservative buffer limits for validating display meshes crossing the remote boundary (C05/C10).
pub const PROOF_MESH_LIMITS: MeshBufferLimits = MeshBufferLimits {
    positions: 2_000_000,
    triangles: 4_000_000,
    edges: 500_000,
    stations: 4_000_000,
    faces: 1_000_000,
    unowned_face: Some(u32::MAX),
};

/// Active tool presentation carried in a [`ProofSnapshot`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolPresentation {
    /// No modelling tool is currently open.
    None,
    /// An open tool whose borrowed fields translated cleanly into an owned `ui-intent` snapshot.
    Supported { command: String, described: Box<Described> },
    /// An open tool that emitted a control/accessory variant not supported across the boundary.
    Unsupported { command: String, reason: String },
}

/// One CPU-meshed body in a [`ScenePayload`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayBody {
    pub name: String,
    pub mesh: Mesh,
    pub color: [u8; 3],
    pub closed: bool,
    pub volume_mm3: Option<f64>,
}

/// Complete, immutable display scene projected on the native host without GPU initialization.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenePayload {
    pub scene_id: u64,
    pub bodies: Vec<DisplayBody>,
    pub bounds_min: Option<[f64; 3]>,
    pub bounds_max: Option<[f64; 3]>,
}

impl ScenePayload {
    /// Validate finite coordinates, buffer bounds, unique non-empty body names, and finite scene
    /// bounds before installing a scene on the browser side (C05).
    pub fn validate(&self) -> Result<(), String> {
        let mut names = BTreeSet::new();
        for body in &self.bodies {
            if body.name.trim().is_empty() {
                return Err("scene body has an empty name".into());
            }
            if !names.insert(body.name.as_str()) {
                return Err(format!("duplicate scene body name `{}`", body.name));
            }
            if !body.mesh.buffers_within(PROOF_MESH_LIMITS) {
                return Err(format!("scene body `{}` has invalid or out-of-bounds mesh buffers", body.name));
            }
            if let Some(volume) = body.volume_mm3
                && !volume.is_finite()
            {
                return Err(format!("scene body `{}` has non-finite volume", body.name));
            }
        }
        match (self.bounds_min, self.bounds_max) {
            (Some(min), Some(max)) => {
                for axis in 0..3 {
                    if !min[axis].is_finite() || !max[axis].is_finite() || min[axis] > max[axis] {
                        return Err(format!("scene bounds are invalid on axis {axis}"));
                    }
                }
            }
            (None, None) => {}
            _ => return Err("scene bounds must provide both min and max or neither".into()),
        }
        Ok(())
    }
}

/// Complete authoritative snapshot produced by the hosted native controller for the M0/T02 proof.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofSnapshot {
    pub snapshot_id: u64,
    pub document_revision: u64,
    pub tool: ToolPresentation,
    pub scene: ScenePayload,
    pub can_undo: bool,
    pub can_redo: bool,
    pub feature_count: usize,
    pub body_count: usize,
    pub total_volume_mm3: f64,
    pub applying: bool,
    pub status: Option<String>,
    pub error: Option<String>,
}

/// Action sent across the test-owned transport to the hosted native controller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProofAction {
    /// Semantic UI intent produced by `solidcraft-ui-kit::present`.
    UiIntent { intent: Intent },
    /// Start an explicit supported modelling command (e.g. `"solid.box"`).
    OpenTool { command: String },
    /// Reopen an existing timeline feature in its native dialog for editing.
    EditFeature { feature_id: u64 },
    /// Undo the last committed document transaction.
    Undo,
    /// Redo the last undone document transaction.
    Redo,
    /// Drive one hosted controller completion tick (adopting completed off-thread work).
    Tick,
}

/// Request envelope crossing the test-owned loopback transport.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofIntentRequest {
    pub snapshot_id: Option<u64>,
    pub action: ProofAction,
}

/// Structured refusal codes returned by the hosted native controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RefusalCode {
    StaleToolEpoch,
    NoActiveTool,
    UnsupportedTool,
    UnknownControl,
    DisabledControl,
    InvalidValue,
    ApplyRefused,
    Busy,
    NothingToUndo,
    NothingToRedo,
    UnknownFeature,
}

/// Outcome of handling one [`ProofIntentRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntentOutcome {
    Updated,
    Applied,
    Cancelled,
    Pending,
    Refused { code: RefusalCode, message: String },
}

/// Reply returned by the hosted native controller with the settled authoritative snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofIntentReply {
    pub outcome: IntentOutcome,
    pub snapshot: ProofSnapshot,
}

#[cfg(test)]
mod tests {
    use super::*;
    use cad_values::Vec3;
    use solidcraft_ui_intent::{Act, InstanceEpoch, NodeId, Phase, ValueData};

    fn unit_triangle_mesh() -> Mesh {
        Mesh {
            positions: vec![Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 1.0, 0.0)],
            normals: vec![Vec3::new(0.0, 0.0, 1.0); 3],
            triangles: vec![[0, 1, 2]],
            tri_face: vec![0],
            edges: vec![vec![Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0)]],
            ..Default::default()
        }
    }

    #[test]
    fn request_and_reply_round_trip_json() -> Result<(), Box<dyn std::error::Error>> {
        let intent = Intent {
            node: NodeId::new("tool_panel/fields/height")?,
            instance: InstanceEpoch { module: "tool_panel".into(), instance: 7 },
            act: Act::Set(ValueData::Expression("10 mm".into())),
            phase: Phase::Commit,
        };
        let req = ProofIntentRequest { snapshot_id: Some(3), action: ProofAction::UiIntent { intent } };
        let json = serde_json::to_string(&req)?;
        let decoded: ProofIntentRequest = serde_json::from_str(&json)?;
        assert_eq!(decoded, req);

        let scene = ScenePayload {
            scene_id: 2,
            bodies: vec![DisplayBody {
                name: "Body1".into(),
                mesh: unit_triangle_mesh(),
                color: [160, 175, 195],
                closed: true,
                volume_mm3: Some(1000.0),
            }],
            bounds_min: Some([0.0, 0.0, 0.0]),
            bounds_max: Some([20.0, 10.0, 5.0]),
        };
        scene.validate()?;
        let reply = ProofIntentReply {
            outcome: IntentOutcome::Applied,
            snapshot: ProofSnapshot {
                snapshot_id: 4,
                document_revision: 2,
                tool: ToolPresentation::None,
                scene,
                can_undo: true,
                can_redo: false,
                feature_count: 1,
                body_count: 1,
                total_volume_mm3: 1000.0,
                applying: false,
                status: Some("Box applied".into()),
                error: None,
            },
        };
        let encoded = serde_json::to_string(&reply)?;
        let decoded_reply: ProofIntentReply = serde_json::from_str(&encoded)?;
        assert_eq!(decoded_reply.outcome, IntentOutcome::Applied);
        assert_eq!(decoded_reply.snapshot.scene.bodies.len(), 1);
        decoded_reply.snapshot.scene.validate()?;
        Ok(())
    }

    #[test]
    fn scene_validation_rejects_corrupt_meshes_and_bounds() {
        let mut bad_index = unit_triangle_mesh();
        bad_index.triangles.push([0, 1, 99]);
        let scene = ScenePayload {
            scene_id: 1,
            bodies: vec![DisplayBody { name: "B1".into(), mesh: bad_index, color: [100, 100, 100], closed: true, volume_mm3: Some(1.0) }],
            bounds_min: Some([0.0, 0.0, 0.0]),
            bounds_max: Some([1.0, 1.0, 1.0]),
        };
        assert!(scene.validate().is_err());

        let mut bad_nan = unit_triangle_mesh();
        bad_nan.positions[0] = Vec3::new(f64::NAN, 0.0, 0.0);
        let scene_nan = ScenePayload {
            scene_id: 1,
            bodies: vec![DisplayBody { name: "B1".into(), mesh: bad_nan, color: [100, 100, 100], closed: true, volume_mm3: Some(1.0) }],
            bounds_min: None,
            bounds_max: None,
        };
        assert!(scene_nan.validate().is_err());

        let inverted_bounds = ScenePayload {
            scene_id: 1,
            bodies: vec![DisplayBody { name: "B1".into(), mesh: unit_triangle_mesh(), color: [100, 100, 100], closed: true, volume_mm3: Some(1.0) }],
            bounds_min: Some([5.0, 0.0, 0.0]),
            bounds_max: Some([1.0, 1.0, 1.0]),
        };
        assert!(inverted_bounds.validate().is_err());
    }
}
