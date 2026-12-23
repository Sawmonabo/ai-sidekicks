//! The canvas geometry used at a save and in the builder. Node positions are the upper left
//! corner of the stated box. The node name can truncate, so only the kind and count set the width.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::iter;

use dugong::graphlib::{Graph, GraphOptions};
use dugong::{EdgeLabel, GraphLabel, NodeLabel, RankDir};
use serde::Deserialize;

use super::document::{WorkflowCanvasPoint, WorkflowDocument, WorkflowEdge, WorkflowLayout};
use crate::wire::number::Number;
use crate::wire::record::Record;
use crate::workflow::kind::WORKFLOW_NODE_KIND_NAMES;

// Canvas units use the default type and spacing scale, independent of the page's text size.
const SPACE: f64 = 4.0;
const RING: f64 = 2.0;
const SMALL_TEXT: f64 = 11.0;
const NAME_TEXT: f64 = 13.0;
const LINE_HEIGHT: f64 = 1.5;
const SMALL_LINE: f64 = SMALL_TEXT * LINE_HEIGHT;
const EXTRA_LINE: f64 = SPACE + SMALL_LINE;
const ROW_ICON: f64 = 3.0 * SPACE;
const MONO_ADVANCE_EM: f64 = 0.6;
const COUNT_ADVANCE: f64 = SMALL_TEXT * 0.93 * MONO_ADVANCE_EM;

/// The width and height of a canvas box, in canvas units. A failure or resume time adds one line.
pub fn node_box_size(
    kind_label: &str,
    count_width: f64,
    handles: u32,
    extra_line: bool,
) -> [f64; 2] {
    // Reserve one mono advance at title size per letter and a full em for fallback glyphs.
    let label_width = kind_label
        .chars()
        .map(|letter| {
            if letter.is_ascii() {
                MONO_ADVANCE_EM
            } else {
                1.0
            }
        })
        .sum::<f64>()
        * NAME_TEXT;
    let width = 2.0 * RING + 6.0 * SPACE + ROW_ICON + label_width + 2.0 * SPACE + count_width;
    let rows = NAME_TEXT * LINE_HEIGHT + 2.0 * SMALL_LINE + 2.0 * SPACE;
    let content_height = 2.0 * RING + 4.0 * SPACE + rows;
    let handles_height = 2.0 * RING + (f64::from(handles) + 1.0) * SMALL_LINE;
    let height = content_height.max(handles_height) + if extra_line { EXTRA_LINE } else { 0.0 };
    [width, height]
}

/// The node ids and kinds, in graph order with the trigger first, and their connections.
/// Layout takes no node params or pinned data.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowDrawing {
    nodes: Vec<(String, String)>,
    edges: Vec<WorkflowEdge>,
    #[serde(default)]
    kind_labels: HashMap<String, String>,
    #[serde(default)]
    handle_counts: HashMap<String, usize>,
}

impl From<&WorkflowDocument> for WorkflowDrawing {
    fn from(document: &WorkflowDocument) -> Self {
        let trigger = &document.trigger;
        Self {
            nodes: iter::once((trigger.id.as_str(), trigger.kind.0.as_str()))
                .chain(
                    document
                        .nodes
                        .iter()
                        .map(|node| (node.id.as_str(), node.kind.0.as_str())),
                )
                .map(|(id, kind)| (id.to_owned(), kind.to_owned()))
                .collect(),
            edges: document.edges.clone(),
            kind_labels: HashMap::new(),
            handle_counts: HashMap::new(),
        }
    }
}

/// Why a graph could not be placed.
#[derive(Debug, thiserror::Error)]
pub enum WorkflowLayoutError {
    /// The graph could not be laid out by the layered ranker.
    #[error("the workflow graph could not be laid out")]
    Layout(#[from] dugong::LayoutError),
    /// The ranker gave no finite position for a node.
    #[error("a workflow node has no canvas position")]
    Position,
    /// A node id cannot be stored as a canvas key.
    #[error("a workflow node id is not a canvas key")]
    Key,
}

impl WorkflowDrawing {
    /// Places the graph left to right. The daemon reserves the widest English compact count,
    /// while a renderer can pass the width from its own locale.
    pub fn layout(&self, count_width: Option<f64>) -> Result<WorkflowLayout, WorkflowLayoutError> {
        let count_width = count_width.unwrap_or(5.0 * COUNT_ADVANCE);
        let mut graph = Graph::<NodeLabel, EdgeLabel, GraphLabel>::new(GraphOptions::default());
        graph.set_graph(GraphLabel {
            rankdir: RankDir::LR,
            ranksep: count_width + 2.0 * SPACE + 2.0 * SMALL_LINE,
            nodesep: 2.0 * EXTRA_LINE,
            ..GraphLabel::default()
        });
        let mut inputs = HashMap::<_, HashSet<_>>::new();
        let mut outputs = HashMap::<_, HashSet<_>>::new();
        for edge in &self.edges {
            outputs
                .entry(edge.source.as_str())
                .or_default()
                .insert(edge.source_handle.as_str());
            inputs
                .entry(edge.target.as_str())
                .or_default()
                .insert(edge.target_handle.as_str());
        }
        for (id, kind) in &self.nodes {
            let handles = inputs
                .get(id.as_str())
                .map_or(0, HashSet::len)
                .max(outputs.get(id.as_str()).map_or(0, HashSet::len))
                .max(self.handle_counts.get(id).copied().unwrap_or_default());
            let label = self
                .kind_labels
                .get(kind)
                .map(String::as_str)
                .or_else(|| {
                    WORKFLOW_NODE_KIND_NAMES
                        .iter()
                        .find_map(|&(key, name)| (key == kind.as_str()).then_some(name))
                })
                .unwrap_or(kind);
            let [width, height] = node_box_size(
                label,
                count_width,
                u32::try_from(handles).expect("a handle per edge at most"),
                false,
            );
            graph.set_node(
                id.as_str(),
                NodeLabel {
                    width,
                    height,
                    ..NodeLabel::default()
                },
            );
        }
        for edge in &self.edges {
            graph.set_edge_with_label(
                edge.source.as_str(),
                edge.target.as_str(),
                EdgeLabel::default(),
            );
        }
        dugong::layout(&mut graph)?;
        let mut nodes = BTreeMap::new();
        for (id, _) in &self.nodes {
            let node = graph.node(id).ok_or(WorkflowLayoutError::Position)?;
            let coordinate = |center: Option<f64>, size| {
                center
                    .and_then(|value| Number::new(value - size / 2.0))
                    .ok_or(WorkflowLayoutError::Position)
            };
            nodes.insert(
                id.clone(),
                WorkflowCanvasPoint {
                    x: coordinate(node.x, node.width)?,
                    y: coordinate(node.y, node.height)?,
                },
            );
        }
        Ok(WorkflowLayout {
            nodes: Record::new(nodes).ok_or(WorkflowLayoutError::Key)?,
            viewport: None,
            notes: None,
        })
    }
}
