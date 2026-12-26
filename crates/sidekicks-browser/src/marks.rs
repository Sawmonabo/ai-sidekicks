//! Resolve marks in viewport CSS pixels against the boxes retained when the picture froze.

use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::preview::marks::{
    PreviewMark, PreviewMarkSendRequest, PreviewMarkSnapshotResponse,
};
use sidekicks_contracts::preview::page::PreviewPageRequest;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_std::mutex_lock::lock;
use url::Url;

use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages;

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

struct Element {
    reference: String,
    bounds: Bounds,
}

/// Compact hit targets outlive changes to the live document, but never the page itself.
pub(crate) struct FrozenPage {
    generation: SafeInt<0>,
    elements: Vec<Element>,
    staged: Option<(ArtifactId, Arc<dyn Fn() + Send + Sync>)>,
}

/// The picture's label and text part. An edit to a staged sheet replaces only its current chip.
pub struct MarkedPage {
    /// Visible label with the frozen page's path.
    pub label: String,
    /// Number of pins, boxes and strokes.
    pub count: SafeInt<1>,
    /// The marks, their page and the hit targets they name.
    pub text: Value,
    previous: Option<ArtifactId>,
    held: Arc<Mutex<Option<FrozenPage>>>,
}

impl MarkedPage {
    /// The earlier artifact, if this sheet has already been staged.
    pub fn previous(&self) -> Option<ArtifactId> {
        self.previous
    }

    /// Advance only after the new attachment is durable. Dropping or replacing the sheet
    /// invalidates this listener, so a late send can never clear a newer sheet.
    pub fn committed(&self, artifact: ArtifactId) -> Weak<dyn Fn() + Send + Sync> {
        let page = Arc::downgrade(&self.held);
        let release: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(held) = page.upgrade() {
                let mut current = lock(&held);
                if current.as_ref().and_then(FrozenPage::artifact_id) == Some(artifact) {
                    *current = None;
                }
            }
        });
        let listener = Arc::downgrade(&release);
        if let Some(sheet) = lock(&self.held).as_mut() {
            sheet.staged = Some((artifact, release));
        }
        listener
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// Freeze the page's element map once. The client already holds the corresponding picture.
    pub async fn freeze_marks(
        &self,
        request: PreviewPageRequest,
    ) -> Result<PreviewMarkSnapshotResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let mut live = session.live.lock().await;
        let frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        let page = self
            .ensure(&session, &mut live, &frame.pages[at], None, false, None)
            .await?;
        let tree = page.commands(None).snapshot_boxes().await?;
        let mut elements = Vec::new();
        collect_elements(&tree, &mut elements, 0., 0.)?;
        // A restarted browser must not match a generation minted before the restart.
        let generation = SafeInt::new(mint_uuid_v7().as_u64_pair().1 & MAX_SAFE_INTEGER)
            .expect("a masked generation fits");
        *lock(&page.snapshots().frozen) = Some(FrozenPage {
            generation,
            elements,
            staged: None,
        });
        Ok(PreviewMarkSnapshotResponse {
            snapshot_generation: generation,
        })
    }

    /// Never contact a changed document at send. A replaced generation has no answer.
    pub async fn resolve_marks(
        &self,
        request: &PreviewMarkSendRequest,
    ) -> Result<Option<MarkedPage>> {
        let session = self.inner.pages.session(request.session_id).await?;
        let live = session.live.lock().await;
        let Some(view) = live.get(&request.page_id) else {
            return Ok(None);
        };
        let held = lock(&view.page.snapshots().frozen);
        let Some(sheet) = held
            .as_ref()
            .filter(|sheet| sheet.generation == request.snapshot_generation)
        else {
            return Ok(None);
        };
        let marks = request.marks.as_slice();
        let count =
            SafeInt::new(u64::try_from(marks.len())?).expect("the frame holds one or more marks");
        let address = Url::parse(request.address.as_str())?;
        let label = format!(
            "{} {} on {}",
            count.get(),
            if count.get() == 1 { "mark" } else { "marks" },
            address.path()
        );
        let resolved = marks
            .iter()
            .map(|mark| sheet.describe(mark))
            .collect::<Vec<_>>();
        let text = json!({"address":request.address,"width":request.width,"marks":resolved});
        Ok(Some(MarkedPage {
            label,
            count,
            text,
            previous: sheet.artifact_id(),
            held: Arc::clone(&view.page.snapshots().frozen),
        }))
    }
}

fn collect_elements(tree: &Value, elements: &mut Vec<Element>, x: f64, y: f64) -> Result<()> {
    let Some(nodes) = tree.as_array() else {
        return Ok(());
    };
    for node in nodes {
        let mut origin = (x, y);
        if let Some(rect) = node.get("box") {
            let mut bounds: Bounds = serde_json::from_value(rect.clone())?;
            bounds.x += x;
            bounds.y += y;
            if node["role"] == "iframe" {
                origin = (bounds.x, bounds.y);
            }
            if bounds.width > 0.
                && bounds.height > 0.
                && let Some(reference) = node["ref"].as_str()
            {
                elements.push(Element {
                    reference: reference.to_owned(),
                    bounds,
                });
            }
        }
        if let Some(children) = node.get("children") {
            collect_elements(children, elements, origin.0, origin.1)?;
        }
    }
    Ok(())
}

impl FrozenPage {
    fn artifact_id(&self) -> Option<ArtifactId> {
        self.staged.as_ref().map(|(artifact, _)| *artifact)
    }

    fn describe(&self, mark: &PreviewMark) -> Value {
        let mut description = json!(mark);
        let target = match mark {
            PreviewMark::Comment { point, .. } => Bounds {
                x: point.x.get(),
                y: point.y.get(),
                width: 0.,
                height: 0.,
            },
            PreviewMark::Box { rect, .. } => Bounds {
                x: rect.x.get(),
                y: rect.y.get(),
                width: rect.width.get(),
                height: rect.height.get(),
            },
            PreviewMark::Stroke { .. } => return description,
        };
        // Only a box that fits nowhere may fall back to a partial overlap.
        let smallest = self
            .elements
            .iter()
            .filter(|element| element.bounds.contains(target))
            .min_by(|left, right| left.bounds.area().total_cmp(&right.bounds.area()));
        let hit = smallest.or_else(|| {
            self.elements
                .iter()
                .filter_map(|element| {
                    let area = element.bounds.overlap(target);
                    (area > 0.).then_some((area, element))
                })
                .max_by(|left, right| left.0.total_cmp(&right.0))
                .map(|(_, element)| element)
        });
        if let Some(element) = hit {
            description["elementRef"] = json!(element.reference);
            description["box"] = json!(element.bounds);
        }
        description
    }
}

impl Bounds {
    fn area(self) -> f64 {
        self.width * self.height
    }

    fn contains(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.x + self.width >= other.x + other.width
            && self.y + self.height >= other.y + other.height
    }

    fn overlap(self, other: Self) -> f64 {
        let width = (self.x + self.width).min(other.x + other.width) - self.x.max(other.x);
        let height = (self.y + self.height).min(other.y + other.height) - self.y.max(other.y);
        width.max(0.) * height.max(0.)
    }
}
