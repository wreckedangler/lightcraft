//! A read-only first pass through a shoot. Uses the same pixel statistics as Assisted Culling
//! without setting flags, storing the measurements or arranging catalog bursts.

use std::collections::HashSet;

use lightcraft_catalog::{Flag, MediaKind, PhotoId};
use lightcraft_pipeline::cull;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cmd::{CommandSpec, always, bad, cmd, photo_id, photo_ids};
use crate::media::{SourceLevel, SourceRef};
use crate::{EngineError, LibrarySource, Result, Session};

const COMMAND: &str = "photo.assessShoot";
const BURST_GAP: f64 = 3.0;
const SIMILARITY: f64 = 0.95;
const LOW_FOCUS: f32 = 15.0;
const STRONG_CLIPPING: f32 = 0.22;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Recommendation {
    Keep,
    Compare,
    Review,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    ExistingPick,
    ExistingReject,
    Rated,
    Edited,
    VirtualCopy,
    ManualBurstPick,
    CameraPreview,
    ReducedInFileSource,
    LowFocus,
    StrongClipping,
    PreferredInGroup,
    SimilarShot,
    NoSimilarShot,
    NoCaptureTime,
    UnknownPhoto,
    DeletedPhoto,
    Video,
    DecodeFailed,
    InvalidPreview,
    Cancelled,
}

impl Reason {
    fn priority(self) -> u8 {
        match self {
            Self::ExistingPick => 3,
            Self::ManualBurstPick => 2,
            Self::Rated | Self::Edited | Self::VirtualCopy => 1,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssessedPhoto {
    pub id: PhotoId,
    /// Empty when the supplied ID is not in the catalog.
    pub filename: String,
    pub recommendation: Recommendation,
    pub reasons: Vec<Reason>,
    /// Preview focus estimate (0–100).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<f32>,
    /// Fraction of preview pixels with clipped highlights or shadows (0–1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipped: Option<f32>,
    /// A report-local burst number, starting at 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<usize>,
    /// The suggested lead photo of this burst, if it has an eligible photo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred: Option<PhotoId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AssessedPhoto {
    fn priority(&self) -> u8 {
        self.reasons.iter().copied().map(Reason::priority).max().unwrap_or_default()
    }

    fn already_rejected(&self) -> bool {
        self.reasons.contains(&Reason::ExistingReject)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssessmentReport {
    pub total: usize,
    pub assessed: usize,
    pub failed: usize,
    pub unattempted: usize,
    pub cancelled: bool,
    /// The number of photos with a Keep recommendation.
    pub suggested: usize,
    pub groups: usize,
    /// All requested photos in the original input order, including errors and cancellation.
    pub photos: Vec<AssessedPhoto>,
}

struct Input {
    photo: AssessedPhoto,
    captured: Option<i64>,
    source: Option<SourceRef>,
}

struct Measurement {
    focus: f32,
    clipped: f32,
    aspect: f32,
    signature: [f32; 64],
}

impl Measurement {
    fn quality(&self) -> f32 {
        self.focus - 40.0 * self.clipped
    }
}

struct Measured {
    photo: AssessedPhoto,
    captured: Option<i64>,
    measurement: Option<Measurement>,
}

/// A snapshot of the input IDs and source references. Running this consumes the snapshot and
/// holds one decoded original at a time, so it can run on a worker without holding a session.
pub struct AssessmentPlan {
    inputs: Vec<Input>,
    gap: f64,
    similarity: f32,
}

impl AssessmentPlan {
    pub fn total(&self) -> usize {
        self.inputs.len()
    }

    /// Report progress before starting and after each attempt. Returning `false` marks the
    /// remaining entries `cancelled` without reading those sources.
    pub fn run(self, mut progress: impl FnMut(usize, usize, &str) -> bool) -> AssessmentReport {
        let total = self.total();
        let mut measured = Vec::with_capacity(total);
        let mut unattempted = 0;
        let mut running = progress(0, total, "");
        for (index, mut input) in self.inputs.into_iter().enumerate() {
            if !running {
                input.photo.reasons.push(Reason::Cancelled);
                input.source = None;
                unattempted += 1;
                measured.push(measure(input));
                continue;
            }
            let row = measure(input);
            running = progress(index + 1, total, &row.photo.filename);
            measured.push(row);
        }

        let groups = assign_bursts(&mut measured, self.gap, self.similarity);
        let assessed = measured.iter().filter(|row| row.measurement.is_some()).count();
        let photos: Vec<_> = measured
            .into_iter()
            .map(|mut row| {
                if row.measurement.is_some() && row.photo.group.is_none() {
                    row.photo.reasons.push(if row.captured.is_none() { Reason::NoCaptureTime } else { Reason::NoSimilarShot });
                }
                row.photo
            })
            .collect();
        let suggested = photos.iter().filter(|photo| photo.recommendation == Recommendation::Keep).count();
        AssessmentReport {
            total,
            assessed,
            failed: total - assessed - unattempted,
            unattempted,
            cancelled: unattempted > 0,
            suggested,
            groups,
            photos,
        }
    }
}

/// Freeze the explicit selection (`ids` or `id`), or every matching photo in the current view
/// when no IDs are supplied. Preparing a plan does not decode any files.
pub fn prepare(session: &mut Session, params: &Value) -> Result<AssessmentPlan> {
    if !params.is_object() && !params.is_null() {
        return Err(bad(COMMAND, "parameters must be an object"));
    }
    let gap = number(params, "burstGap", BURST_GAP, 86_400.0)?;
    let similarity = number(params, "similarity", SIMILARITY, 1.0)? as f32;
    let ids = match (photo_ids(params, COMMAND)?, photo_id(params, COMMAND)?) {
        (Some(_), Some(_)) => return Err(bad(COMMAND, "pass either `ids` or `id`")),
        (Some(ids), None) => ids,
        (None, Some(id)) => vec![id],
        (None, None) => current_view(session),
    };
    let mut seen = HashSet::with_capacity(ids.len());
    if let Some(id) = ids.iter().find(|&&id| !seen.insert(id)) {
        return Err(bad(COMMAND, format!("photo {} was supplied twice", id.0)));
    }
    let inputs = ids.into_iter().map(|id| input(session, id)).collect();
    Ok(AssessmentPlan { inputs, gap, similarity })
}

fn number(params: &Value, key: &str, default: f64, max: f64) -> Result<f64> {
    params.get(key).filter(|v| !v.is_null()).map_or(Ok(default), |v| {
        v.as_f64().filter(|value| (0.0..=max).contains(value)).ok_or_else(|| bad(COMMAND, format!("`{key}` must be a number from 0 to {max}")))
    })
}

fn current_view(session: &mut Session) -> Vec<PhotoId> {
    let visible = session.visible_cloned();
    if visible.is_empty() || session.source == LibrarySource::RecentlyDeleted || !session.catalog.stacks().any(|stack| stack.collapsed) {
        return visible;
    }
    // The grid hides some matching photos in collapsed stacks. Use the view's unstacked query
    // (including held photos), and retain its visible order when inserting the hidden members.
    let catalog = &session.catalog;
    let matching: HashSet<_> = match &session.base {
        Some((_, revision, ids)) if *revision == catalog.revision => ids.iter().copied().collect(),
        _ => catalog.query(&session.view_filter(session.source, &session.filter), &session.sort).into_iter().collect(),
    };
    let stacks = catalog.stack_index();
    let mut ids = Vec::with_capacity(visible.len());
    for id in visible {
        match stacks.get(&id).and_then(|(stack, _)| catalog.stack(*stack)).filter(|stack| stack.collapsed) {
            Some(stack) => ids.extend(stack.photos.iter().copied().filter(|id| {
                matching.contains(id)
                    && (session.source != LibrarySource::Missing || crate::cmd::missing::is_missing(catalog, &session.media.availability, *id))
            })),
            None => ids.push(id),
        }
    }
    ids
}

fn input(session: &mut Session, id: PhotoId) -> Input {
    let mut photo = AssessedPhoto {
        id,
        filename: String::new(),
        recommendation: Recommendation::Unavailable,
        reasons: Vec::new(),
        focus: None,
        clipped: None,
        group: None,
        preferred: None,
        error: None,
    };
    let Some(record) = session.catalog.photo(id) else {
        photo.reasons.push(Reason::UnknownPhoto);
        return Input { photo, captured: None, source: None };
    };
    photo.filename.clone_from(&record.file_name);
    if record.deleted || record.kind == MediaKind::Video {
        photo.reasons.push(if record.deleted { Reason::DeletedPhoto } else { Reason::Video });
        return Input { photo, captured: None, source: None };
    }

    match record.flag {
        Flag::Pick => photo.reasons.push(Reason::ExistingPick),
        Flag::Reject => photo.reasons.push(Reason::ExistingReject),
        Flag::None => {}
    }
    if record.rating > 0 {
        photo.reasons.push(Reason::Rated);
    }
    if record.is_edited() {
        photo.reasons.push(Reason::Edited);
    }
    if record.copy_of.is_some() {
        photo.reasons.push(Reason::VirtualCopy);
    }
    if record.analysis.is_some_and(|analysis| analysis.by_hand() && analysis.best) {
        photo.reasons.push(Reason::ManualBurstPick);
    }
    if record.preview_only.is_some() {
        photo.reasons.push(Reason::CameraPreview);
    }
    let captured = record.captured.as_deref().and_then(lightcraft_meta::DateTime::parse_iso).map(|time| time.unix_seconds());
    // Read the original under its own locator. No smart preview or denoise file stands in for
    // it, and a reduced in-file preview can be used by the existing thumbnail decoder.
    let mut source = session.media.origin_ref(&record.source, SourceLevel::Thumb.max_edge());
    if let SourceRef::File { reduced, .. } = &mut source {
        *reduced = session.media.reduced_loader.clone();
    }
    Input { photo, captured, source: Some(source) }
}

fn measure(input: Input) -> Measured {
    let Input { mut photo, captured, source } = input;
    let measurement = source.and_then(|source| match source.load_source() {
        Ok(decoded) => {
            let image = &decoded.image;
            if decoded.reduced {
                photo.reasons.push(Reason::ReducedInFileSource);
            }
            let measurement =
                (image.width > 0 && image.height > 0 && image.width.checked_mul(image.height) == Some(image.data.len())).then(|| Measurement {
                    focus: cull::sharpness(image),
                    clipped: cull::clipped(image),
                    aspect: image.width as f32 / image.height as f32,
                    signature: cull::signature(image),
                });
            match measurement.filter(|m| m.focus.is_finite() && m.clipped.is_finite() && m.signature.iter().all(|v| v.is_finite())) {
                Some(m) => {
                    photo.focus = Some((m.focus * 10.0).round() / 10.0);
                    photo.clipped = Some(m.clipped);
                    if m.focus < LOW_FOCUS {
                        photo.reasons.push(Reason::LowFocus);
                    }
                    if m.clipped > STRONG_CLIPPING {
                        photo.reasons.push(Reason::StrongClipping);
                    }
                    let potential_issue = m.focus < LOW_FOCUS || m.clipped > STRONG_CLIPPING;
                    photo.recommendation = if photo.already_rejected() || (photo.priority() == 0 && potential_issue) {
                        Recommendation::Review
                    } else {
                        Recommendation::Keep
                    };
                    Some(m)
                }
                None => {
                    photo.reasons.push(Reason::InvalidPreview);
                    None
                }
            }
        }
        Err(error) => {
            photo.reasons.push(Reason::DecodeFailed);
            photo.error = Some(error);
            None
        }
    });
    Measured { photo, captured, measurement }
}

fn looks_like(a: &Measured, b: &Measured, threshold: f32) -> bool {
    match (&a.measurement, &b.measurement) {
        (Some(a), Some(b)) => {
            a.aspect.max(b.aspect) / a.aspect.min(b.aspect) <= 1.12
                && cull::similarity(&a.signature, &b.signature) >= threshold
                && cull::similarity(&a.signature, &a.signature) >= 0.99
                && cull::similarity(&b.signature, &b.signature) >= 0.99
        }
        _ => false,
    }
}

fn assign_bursts(rows: &mut [Measured], gap: f64, similarity: f32) -> usize {
    let mut timed: Vec<_> = rows.iter().enumerate().filter_map(|(i, row)| row.captured.map(|t| (i, t))).collect();
    timed.sort_by_key(|&(i, t)| (t, rows[i].photo.id));
    let mut start = 0;
    let mut groups = 0;
    for end in 1..=timed.len() {
        let (anchor, anchor_time) = timed[start];
        let previous = timed[end - 1].0;
        if timed.get(end).is_some_and(|&(next, t)| {
            t.saturating_sub(anchor_time) as f64 <= gap
                && looks_like(&rows[anchor], &rows[next], similarity)
                && looks_like(&rows[previous], &rows[next], similarity)
        }) {
            continue;
        }
        if end - start >= 2 {
            groups += 1;
            assign_group(rows, &timed[start..end], groups);
        }
        start = end;
    }
    groups
}

fn assign_group(rows: &mut [Measured], members: &[(usize, i64)], group: usize) {
    let mut best = None;
    for &(i, _) in members {
        let row = &rows[i];
        if let Some(m) = &row.measurement
            && !row.photo.already_rejected()
        {
            let rank = (row.photo.priority(), row.photo.recommendation == Recommendation::Keep, m.quality());
            if best.is_none_or(|(_, previous)| rank > previous) {
                best = Some((i, rank));
            }
        }
    }
    let preferred = best.map(|(i, _)| rows[i].photo.id);
    for &(i, _) in members {
        let photo = &mut rows[i].photo;
        photo.group = Some(group);
        photo.preferred = preferred;
        photo.reasons.push(if preferred == Some(photo.id) { Reason::PreferredInGroup } else { Reason::SimilarShot });
        if preferred != Some(photo.id) && photo.recommendation == Recommendation::Keep && photo.priority() == 0 {
            photo.recommendation = Recommendation::Compare;
        }
    }
}

fn assess(session: &mut Session, params: &Value) -> Result<Value> {
    let report = prepare(session, params)?.run(|_, _, _| true);
    serde_json::to_value(report).map_err(|error| EngineError::Other(error.to_string()))
}

pub(crate) fn spec() -> CommandSpec {
    cmd!(query "photo.assessShoot", "Assess Shoot", [], None,
        "{ids? or id?, burstGap?: seconds 0..86400 (3), similarity?: 0..1 (0.95)} — assess the explicitly named photos or every photo matching the current view, including collapsed stack members. Estimate focus (0..100) and clipped preview pixels (0..1), and compare near-identical shots taken close together. Prefer existing picks and edited, rated or otherwise protected photos. Within each priority prefer photos without a technical concern, then rank by focus − 40 × clipped. Returns recommendations and failures for every requested photo without changing the catalog → {total, assessed, failed, unattempted, cancelled, suggested, groups, photos: [{id, filename, recommendation, reasons, focus?, clipped?, group?, preferred?, error?}]}",
        always, assess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::{Op, Photo, Source};
    use lightcraft_raster::Rgb32f;
    use serde_json::json;
    use std::sync::Arc;

    fn photo(id: u64, secs: u32) -> Photo {
        let file_name = format!("IMG_{id}.RAF");
        let mut p = Photo::new(PhotoId(id), Source::File { path: file_name.clone() }, &file_name, "RAF", 128, 96, "2026-12-07T13:00:00");
        p.captured = Some(format!("2026-12-07T12:00:{secs:02}"));
        p
    }

    fn session(photos: impl IntoIterator<Item = Photo>) -> Session {
        let mut s = Session::new();
        for p in photos {
            s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
        }
        s.media.reduced_loader = Some(Arc::new(|path, _, _| {
            if path == "IMG_6.RAF" {
                return Err("source is offline".into());
            }
            let rgb = Rgb32f::from_fn(128, 96, |x, y| {
                let bright_side = if path == "IMG_5.RAF" { y < 48 } else { x < 64 };
                let base = if bright_side { 0.18 } else { 0.48 };
                let texture = if (x + y) % 2 == 0 { 0.05 } else { -0.05 };
                [base + texture; 3]
            });
            Ok((rgb, Default::default(), false))
        }));
        s
    }

    #[test]
    fn prefers_protected_photos_and_keeps_variety_without_editing_the_catalog() {
        let mut picked = photo(2, 1);
        picked.flag = Flag::Pick;
        let mut edited = photo(3, 2);
        Arc::make_mut(&mut edited.develop).light.exposure = 1.0;
        let mut s = session([photo(1, 0), picked, edited, photo(4, 36), photo(5, 3)]);
        let revision = s.catalog.revision;
        let undo = s.undo.len();
        let report: AssessmentReport = serde_json::from_value(s.execute(COMMAND, &json!({"ids": [4, 3, 1, 2, 5]})).unwrap()).unwrap();

        assert_eq!(report.photos.iter().map(|p| p.id.0).collect::<Vec<_>>(), [4, 3, 1, 2, 5]);
        assert_eq!((report.total, report.assessed, report.failed, report.groups), (5, 5, 0, 1));
        assert_eq!(report.photos[2].recommendation, Recommendation::Compare);
        assert_eq!(report.photos[2].preferred, Some(PhotoId(2)));
        assert_eq!(report.photos[1].recommendation, Recommendation::Keep);
        assert_eq!(report.photos[1].group, report.photos[2].group);
        assert!(report.photos[1].reasons.contains(&Reason::Edited));
        assert!(report.photos[3].reasons.contains(&Reason::PreferredInGroup));
        assert_eq!(report.photos[0].recommendation, Recommendation::Keep);
        assert_eq!(report.photos[4].group, None);
        assert_eq!(s.catalog.revision, revision);
        assert_eq!(s.undo.len(), undo);
        assert_eq!(s.catalog.photo(PhotoId(2)).unwrap().flag, Flag::Pick);
        assert!(s.catalog.photo(PhotoId(1)).unwrap().analysis.is_none());
    }

    #[test]
    fn enumerates_missing_and_cancelled_inputs_and_refuses_duplicate_ids() {
        let mut s = session([photo(6, 5), photo(1, 0)]);
        let report = prepare(&mut s, &json!({"ids": [6, 99, 1]})).unwrap().run(|_, _, _| true);
        assert_eq!((report.total, report.assessed, report.failed, report.unattempted), (3, 1, 2, 0));
        assert_eq!(report.photos[0].error.as_deref(), Some("source is offline"));
        assert_eq!(report.photos[1].reasons, [Reason::UnknownPhoto]);

        let plan = prepare(&mut s, &json!({"ids": [1, 6, 99]})).unwrap();
        let mut progress = Vec::new();
        let report = plan.run(|done, total, _| {
            progress.push((done, total));
            done < 1
        });
        assert_eq!(progress, [(0, 3), (1, 3)]);
        assert!(report.cancelled);
        assert_eq!((report.total, report.assessed, report.failed, report.unattempted), (3, 1, 0, 2));
        assert!(report.photos[1..].iter().all(|p| p.recommendation == Recommendation::Unavailable && p.reasons.contains(&Reason::Cancelled)));
        assert!(prepare(&mut s, &json!({"ids": [1, 1]})).is_err());
        assert!(prepare(&mut s, &json!({"ids": "1"})).is_err());
        assert!(prepare(&mut s, &json!({"ids": [], "burstGap": -1})).is_err());
    }

    #[test]
    fn all_matching_photos_include_hidden_stack_members_but_respect_view_filters() {
        let mut cover = photo(1, 0);
        cover.rating = 3;
        let mut hidden = photo(2, 1);
        hidden.rating = 4;
        let mut s = session([cover, hidden, photo(3, 2)]);
        let stack = s.catalog.group_ops(PhotoId(1), &[PhotoId(1), PhotoId(2), PhotoId(3)], true).unwrap();
        s.catalog.apply(stack).unwrap();
        s.filter.rating = 3;
        assert_eq!(s.visible_cloned(), [PhotoId(1)]);
        let plan = prepare(&mut s, &json!({})).unwrap();
        assert_eq!(plan.total(), 2);
        let report = plan.run(|_, _, _| true);
        assert_eq!(report.photos.iter().map(|p| p.id.0).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(prepare(&mut s, &json!({"ids": []})).unwrap().total(), 0);
    }
}
