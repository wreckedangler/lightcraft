//! Non-destructive develop pass for a shooting. Decode off the catalog thread, then commit a single undo step.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lightcraft_catalog::{Op, Photo, PhotoId};
use lightcraft_develop::{Crop, DevelopSettings, Preset, WbMode, controls};
use lightcraft_geom::{CropGeometry, MIN_CROP_FRACTION, Rect};
use lightcraft_pipeline::SourceInfo;
use lightcraft_pipeline::{auto, local, upright};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cmd::{CommandSpec, bad, check_recipe, cmd, has_selection};
use crate::media::{SourceLevel, SourceRef};
use crate::presets::apply_preset_to_photo;
use crate::{Result, Session};

const COMMAND: &str = "workflow.develop";
const LABEL: &str = "Shooting Adjustments";

pub fn specs() -> Vec<CommandSpec> {
    vec![CommandSpec {
        explicit_targets: true,
        ..cmd!(
            "workflow.develop",
            "Shooting Adjustments",
            [],
            None,
            "{ids?, preset?: in-library ID or unique name, styleAdjustments?: [{id: shared numeric develop control, value: absolute value in its control range}], autoTone?: true, autoWhiteBalance?: true, lensCorrections?: true, autoCrop?: false (straighten), includeEdited?: false, crops?: [{id, rect: [x0,y0,x1,y1]}]} — apply one reversible develop batch with per-photo outcomes. Style adjustments apply after the preset and technical corrections and only set their named controls. Explicit crops use the oriented, straightened full-photo frame (0..1) and may replace the named photo's crop. Ordinary corrections skip edited photos unless includeEdited is true; automatic straightening preserves existing crops. Named preset tone takes precedence over auto tone.",
            has_selection,
            |s, p| prepare(s, p)?.run(|_, _, _| true).commit(s)
        )
    }]
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Options {
    id: Option<PhotoId>,
    ids: Option<Vec<PhotoId>>,
    preset: Option<String>,
    style_adjustments: Vec<StyleAdjustment>,
    auto_tone: bool,
    auto_white_balance: bool,
    lens_corrections: bool,
    auto_crop: bool,
    include_edited: bool,
    crops: Vec<CompositionCrop>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            id: None,
            ids: None,
            preset: None,
            style_adjustments: Vec::new(),
            auto_tone: true,
            auto_white_balance: true,
            lens_corrections: true,
            auto_crop: false,
            include_edited: false,
            crops: Vec::new(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StyleAdjustment {
    id: String,
    value: f64,
}

/// Validate a style adjustment array independently of a particular photo or catalog.
pub fn validate_style_adjustments(adjustments: &Value) -> Result<()> {
    let entries: Vec<StyleAdjustment> =
        serde_json::from_value(adjustments.clone()).map_err(|err| bad(COMMAND, format!("styleAdjustments: {err}")))?;
    check_style_adjustments(&entries)
}

fn check_style_adjustments(adjustments: &[StyleAdjustment]) -> Result<()> {
    let max = controls::CONTROLS.len();
    if adjustments.len() > max {
        return Err(bad(COMMAND, format!("styleAdjustments accepts at most {max} controls")));
    }
    let recipe = adjustments.iter().map(|entry| (entry.id.clone(), entry.value)).collect::<Vec<_>>();
    check_recipe(&recipe).map_err(|err| bad(COMMAND, format!("styleAdjustments: {err}")))?;
    let mut seen = HashSet::with_capacity(adjustments.len());
    for StyleAdjustment { id, value } in adjustments {
        if !seen.insert(id) {
            return Err(bad(COMMAND, format!("duplicate style control `{id}`")));
        }
        if let Some(spec) = controls::find(id)
            && !(spec.min..=spec.max).contains(value)
        {
            return Err(bad(COMMAND, format!("style control `{id}` must be between {} and {}", spec.min, spec.max)));
        }
    }
    Ok(())
}

/// The numeric controls an authored style may set, with their native range and unit.
pub fn style_controls() -> Value {
    #[derive(Serialize)]
    struct StyleControl<'a> {
        #[serde(flatten)]
        control: &'a controls::ControlSpec,
        unit: &'static str,
    }
    let controls = controls::CONTROLS
        .iter()
        .filter(|spec| check_recipe(&[(spec.id.to_string(), spec.default)]).is_ok())
        .map(|control| {
            let unit = match control.id {
                "light.exposure" | "hdr.maxEv" => "EV",
                "detail.sharpenRadius" => "pixels",
                id if id.starts_with("grading.") && id.ends_with(".hue") => "degrees",
                _ => "slider points",
            };
            StyleControl { control, unit }
        })
        .collect::<Vec<_>>();
    serde_json::json!(controls)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompositionCrop {
    id: PhotoId,
    rect: [f64; 4],
}

struct Input {
    id: PhotoId,
    photo: Option<Arc<Photo>>,
    source: Option<SourceRef>,
    source_info: Option<SourceInfo>,
    crop: Option<Rect>,
    protect_edits: bool,
    straighten: bool,
}

pub struct PreparedDevelop {
    library: u64,
    options: Options,
    preset: Option<Preset>,
    inputs: Vec<Input>,
}

/// Snapshot the selected photos and validate the entire recipe before running it.
pub fn prepare(s: &mut Session, params: &Value) -> Result<PreparedDevelop> {
    let mut options: Options =
        if params.is_null() { Options::default() } else { serde_json::from_value(params.clone()).map_err(|err| bad(COMMAND, err.to_string()))? };
    check_style_adjustments(&options.style_adjustments)?;
    if options.ids.is_some() && options.id.is_some() {
        return Err(bad(COMMAND, "use either `id` or `ids`"));
    }
    let ids = options.ids.take().or_else(|| options.id.map(|id| vec![id])).unwrap_or_else(|| s.selected());
    if ids.is_empty() {
        return Err(bad(COMMAND, "no photos selected"));
    }
    let mut requested = HashSet::with_capacity(ids.len());
    let ids = ids.into_iter().filter(|id| requested.insert(*id)).collect::<Vec<_>>();
    let preset = options.preset.as_deref().map(|name| find_preset(s, name)).transpose()?.cloned();
    let mut crops = HashMap::with_capacity(options.crops.len());
    for CompositionCrop { id, rect: [x0, y0, x1, y1] } in std::mem::take(&mut options.crops) {
        if !requested.contains(&id) || s.catalog.photo(id).is_none() {
            return Err(bad(COMMAND, format!("crop photo {} must be a requested catalog photo", id.0)));
        }
        if !(0.0 <= x0 && x0 < x1 && x1 <= 1.0 && 0.0 <= y0 && y0 < y1 && y1 <= 1.0) {
            return Err(bad(COMMAND, format!("crop for photo {} needs ordered coordinates in 0..1", id.0)));
        }
        if crops.insert(id, Rect::new(x0, y0, x1, y1)).is_some() {
            return Err(bad(COMMAND, format!("more than one crop for photo {}", id.0)));
        }
    }
    let inputs = ids
        .into_iter()
        .map(|id| {
            let photo = s.catalog.photo(id).cloned();
            let crop = crops.remove(&id);
            let protect_edits = !options.include_edited && photo.as_ref().is_some_and(|photo| photo.is_edited());
            let straighten = options.auto_crop
                && crop.is_none()
                && photo.as_ref().is_some_and(|photo| photo.develop.crop == Crop::default() && photo.develop.geometry.is_identity());
            let eligible = photo.as_ref().filter(|photo| photo.in_library() && !photo.is_video() && !protect_edits);
            let source_info = eligible.map(|_| s.source_info(id));
            let source = eligible.and_then(|photo| {
                let level = if straighten {
                    SourceLevel::Preview
                } else if options.auto_tone || options.auto_white_balance {
                    SourceLevel::Thumb
                } else {
                    return None;
                };
                if let Some((preset, info)) = preset.as_ref().zip(source_info.as_ref())
                    && (preset.settings["profile"].get("id").is_some()
                        || preset.settings["detail"].get("nr_outliers").is_some()
                        || preset.settings.get("disabled_sections").is_some())
                {
                    // A preset can select a different raw decoder profile or hot-pixel setting.
                    // Analyze that source on the very first run, as a repeated run would.
                    let decoded_with = apply_preset_to_photo(preset, &photo.develop, None, 1.0, info);
                    if decoded_with.profile.id != photo.develop.profile.id || decoded_with.removes_hot_pixels() != photo.develop.removes_hot_pixels()
                    {
                        let mut planned = (**photo).clone();
                        planned.develop = Arc::new(decoded_with);
                        return Some(s.media.source_ref(&planned, level));
                    }
                }
                Some(s.media.source_ref(photo, level))
            });
            Input { id, photo, source, source_info, crop, protect_edits, straighten }
        })
        .collect();
    Ok(PreparedDevelop { library: s.library_generation(), options, preset, inputs })
}

fn find_preset<'a>(s: &'a Session, key: &str) -> Result<&'a Preset> {
    let key = key.trim();
    if let Some(preset) = s.presets.iter().find(|preset| preset.id == key) {
        return Ok(preset);
    }
    let name = key.to_lowercase();
    let mut matches = s.presets.iter().filter(|preset| preset.name.to_lowercase() == name);
    match (matches.next(), matches.next()) {
        (Some(preset), None) => Ok(preset),
        (None, _) => Err(bad(COMMAND, format!("unknown develop preset `{key}`"))),
        _ => Err(bad(COMMAND, format!("more than one develop preset is named `{key}`; use its ID"))),
    }
}

impl PreparedDevelop {
    pub fn len(&self) -> usize {
        self.inputs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
    }

    /// Progress receives the processed count, total and current file name, and returns true to continue.
    /// A cancelled step commits none of its prepared adjustments.
    pub fn run(self, mut progress: impl FnMut(usize, usize, &str) -> bool) -> CompletedDevelop {
        let total = self.len();
        let mut results = Vec::with_capacity(total);
        let mut cancelled = false;
        for (index, input) in self.inputs.into_iter().enumerate() {
            let name = input.photo.as_ref().map(|photo| photo.file_name.as_str()).unwrap_or_default();
            cancelled |= !cancelled && !progress(index, total, name);
            let outcome = if cancelled { Outcome::Cancelled } else { input.adjust(&self.options, self.preset.as_ref()) };
            results.push((input.id, input.photo, outcome));
        }
        cancelled |= !cancelled && !progress(total, total, "");
        if cancelled {
            for (_, _, outcome) in &mut results {
                if matches!(outcome, Outcome::Prepared { .. }) {
                    *outcome = Outcome::Cancelled;
                }
            }
        }
        let preset = self.preset.map(|preset| serde_json::json!({"id": preset.id, "name": preset.name}));
        CompletedDevelop { library: self.library, preset, style_adjustments: self.options.style_adjustments, cancelled, results }
    }
}

enum Outcome {
    Prepared { settings: Box<DevelopSettings>, changes: Vec<&'static str>, notes: Vec<&'static str> },
    Unchanged { notes: Vec<&'static str> },
    Skipped(&'static str),
    Failed(String),
    Cancelled,
}

impl Input {
    fn adjust(&self, options: &Options, preset: Option<&Preset>) -> Outcome {
        let Some(photo) = &self.photo else { return Outcome::Failed("The photo is not in the catalog".into()) };
        if !photo.in_library() {
            return Outcome::Skipped("Only photos in the library can be adjusted");
        }
        if photo.is_video() {
            return Outcome::Skipped("This item is a video");
        }
        if self.protect_edits && self.crop.is_none() {
            return Outcome::Unchanged { notes: vec!["Existing edits were kept"] };
        }
        let before = &*photo.develop;
        let mut next = before.clone();
        let mut preset_changed = false;
        let mut style_changed = false;
        let mut notes = Vec::new();
        let (w, h) = (f64::from(photo.width.max(1)), f64::from(photo.height.max(1)));
        let (w, h) = if before.orientation.swaps_axes() { (h, w) } else { (w, h) };

        if !self.protect_edits {
            let decoded = match self.source.as_ref().map(SourceRef::load_source).transpose() {
                Ok(decoded) => decoded,
                Err(err) => return Outcome::Failed(err),
            };
            let header = self.source_info.clone().unwrap_or_default();
            let info = match &decoded {
                Some(source) => source.info_or(header),
                None => header,
            };
            if options.lens_corrections {
                next.optics.lens_profile |= info.lens.is_some();
                next.optics.remove_ca |= info.raw;
            }
            if options.auto_white_balance
                && let Some(source) = &decoded
            {
                let (temp, tint) = auto::auto_wb(&source.image, &info);
                local::normalize_wb(&mut next, &info);
                next.wb.mode = WbMode::Auto;
                next.wb.temp = temp.clamp(2000.0, 50000.0);
                next.wb.tint = tint.clamp(-150.0, 150.0);
            }
            if let Some(preset) = preset {
                let mut styled = apply_preset_to_photo(preset, &next, None, 1.0, &info);
                // Composition is only changed by this photo's explicit crop, or by opted-in straightening.
                if styled.crop != before.crop || styled.orientation != before.orientation || styled.geometry != before.geometry {
                    notes.push("Composition settings in the preset were left out");
                }
                styled.crop = before.crop;
                styled.orientation = before.orientation;
                styled.geometry = before.geometry.clone();
                preset_changed = styled != next;
                next = styled;
            }
            if options.auto_tone
                && let Some(source) = &decoded
            {
                let tone = auto::auto_tone(&source.image, &info, &next);
                apply_auto_tone(&mut next, tone, preset);
            }
            for StyleAdjustment { id, value } in &options.style_adjustments {
                let previous = controls::get(&next, id);
                if !controls::set(&mut next, id, *value) {
                    return Outcome::Failed(format!("Style control `{id}` could not be applied"));
                }
                style_changed |= controls::get(&next, id) != previous;
            }
            if options.auto_crop && self.crop.is_none() {
                if !self.straighten {
                    notes.push("The existing crop or perspective correction was kept");
                } else if let Some(source) = &decoded {
                    let angle = upright::level_degrees(&source.image, &info, &next).filter(|angle| (0.25..=5.0).contains(&angle.abs()));
                    if let Some(angle) = angle {
                        next.crop.geometry = before.crop.geometry.with_angle((angle * 100.0).round() / 100.0, w, h);
                    } else {
                        notes.push("No small, reliable straightening adjustment was found");
                    }
                }
            }
        }

        if let Some(rect) = self.crop {
            let geometry = CropGeometry { rect, angle: before.crop.geometry.angle }.constrained(w, h);
            let minimum = MIN_CROP_FRACTION * w.min(h) * (1.0 - 1e-9);
            if geometry.rect.width() * w < minimum || geometry.rect.height() * h < minimum {
                return Outcome::Failed("The requested crop is too small for this photo".into());
            }
            if geometry.rect != rect {
                notes.push("The requested crop was fitted inside the photo");
            }
            next.crop.geometry = geometry;
        }
        if next == *before {
            return Outcome::Unchanged { notes };
        }
        let changes = [
            (preset_changed, "preset"),
            (style_changed, "style"),
            (next.wb != before.wb, "whiteBalance"),
            (next.light != before.light || next.color != before.color, "tone"),
            (next.optics != before.optics, "optics"),
            (next.crop != before.crop, "crop"),
        ]
        .into_iter()
        .filter_map(|(changed, name)| changed.then_some(name))
        .collect();
        Outcome::Prepared { settings: Box::new(next), changes, notes }
    }
}

fn apply_auto_tone(next: &mut DevelopSettings, tone: auto::AutoTone, preset: Option<&Preset>) {
    let unnamed = |group: &str, key: &str| preset.is_none_or(|preset| preset.settings[group].get(key).is_none());
    for (key, target, estimate) in [
        ("exposure", &mut next.light.exposure, tone.exposure),
        ("contrast", &mut next.light.contrast, tone.contrast),
        ("highlights", &mut next.light.highlights, tone.highlights),
        ("shadows", &mut next.light.shadows, tone.shadows),
        ("whites", &mut next.light.whites, tone.whites),
        ("blacks", &mut next.light.blacks, tone.blacks),
    ] {
        if unnamed("light", key) {
            *target = estimate;
        }
    }
    for (key, target, estimate) in
        [("vibrance", &mut next.color.vibrance, tone.vibrance), ("saturation", &mut next.color.saturation, tone.saturation)]
    {
        if unnamed("color", key) {
            *target = estimate;
        }
    }
}

pub struct CompletedDevelop {
    library: u64,
    preset: Option<Value>,
    style_adjustments: Vec<StyleAdjustment>,
    cancelled: bool,
    results: Vec<(PhotoId, Option<Arc<Photo>>, Outcome)>,
}

#[derive(Serialize)]
struct PhotoResult {
    id: PhotoId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<&'static str>,
}

#[derive(Default, Serialize)]
struct Counts {
    selected: usize,
    changed: usize,
    unchanged: usize,
    skipped: usize,
    failed: usize,
    cancelled: usize,
}

impl CompletedDevelop {
    /// Apply this result durably, including prefs-controlled sidecars, as one undo step for this library.
    pub fn apply(self, s: &mut Session) -> Result<Value> {
        s.execute_fn(COMMAND, |s| self.commit(s))
    }

    fn commit(self, s: &mut Session) -> Result<Value> {
        let same_library = s.library_generation() == self.library;
        let mut counts = Counts { selected: self.results.len(), ..Counts::default() };
        let mut results = Vec::with_capacity(counts.selected);
        let mut ops = Vec::new();
        for (id, before, outcome) in self.results {
            let name = before.as_ref().map(|photo| photo.file_name.clone());
            let mut row = PhotoResult { id, name, status: "unchanged", reason: None, changes: Vec::new(), notes: Vec::new() };
            match outcome {
                Outcome::Prepared { settings, changes, notes } => {
                    let still_matches = same_library
                        && before.as_deref().zip(s.catalog.photo(id)).is_some_and(|(old, now)| same_input(old, now))
                        && s.interaction.as_ref().is_none_or(|edit| edit.photo != id);
                    let op = if still_matches { s.develop_op(id, *settings, LABEL) } else { None };
                    if let Some(op) = op {
                        counts.changed += 1;
                        row.status = "changed";
                        row.changes = changes;
                        row.notes = notes;
                        ops.push(op);
                    } else {
                        counts.skipped += 1;
                        row.status = "skipped";
                        row.reason = Some(if same_library { "The photo changed while it was being analyzed" } else { "The library changed" }.into());
                    }
                }
                Outcome::Unchanged { notes } => {
                    counts.unchanged += 1;
                    row.notes = notes;
                }
                Outcome::Skipped(reason) => {
                    counts.skipped += 1;
                    row.status = "skipped";
                    row.reason = Some(reason.into());
                }
                Outcome::Failed(reason) => {
                    counts.failed += 1;
                    row.status = "failed";
                    row.reason = Some(reason);
                }
                Outcome::Cancelled => {
                    counts.cancelled += 1;
                    row.status = "cancelled";
                    row.reason = Some("Adjustments were cancelled".into());
                }
            }
            results.push(row);
        }
        if !ops.is_empty() {
            s.commit(LABEL, Op::Batch { ops })?;
        }
        Ok(serde_json::json!({
            "photos": results,
            "counts": counts,
            "cancelled": self.cancelled,
            "preset": self.preset,
            "styleAdjustments": self.style_adjustments,
        }))
    }
}

fn same_input(before: &Photo, current: &Photo) -> bool {
    current.in_library()
        && current.source == before.source
        && current.content_hash == before.content_hash
        && current.width == before.width
        && current.height == before.height
        && current.as_shot_wb == before.as_shot_wb
        && current.embedded_lens == before.embedded_lens
        && current.develop == before.develop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::DecodedSource;
    use lightcraft_catalog::Source;
    use lightcraft_raster::Rgb32f;
    use serde_json::json;

    fn add_photo(s: &mut Session, name: &str, readable: bool) -> PhotoId {
        let id = s.catalog.alloc_photo_id();
        let source = if readable { Source::Demo { scene: 0 } } else { Source::File { path: name.into() } };
        let photo = Photo::new(id, source, name, "JPEG", 80, 60, "");
        s.catalog.apply(Op::AddPhoto { photo: Box::new(photo) }).unwrap();
        if readable {
            let image = Rgb32f::from_fn(80, 60, |x, _| [0.05 + x as f32 * 0.003; 3]);
            s.media.insert_source(id, SourceLevel::Thumb, DecodedSource::new(Arc::new(image), None));
        }
        id
    }

    #[test]
    fn shooting_develop_style_overrides_only_its_controls_and_keeps_manual_edits() {
        let mut s = Session::new();
        let plain = add_photo(&mut s, "portrait.jpg", true);
        let protected = add_photo(&mut s, "hand-edited.jpg", true);
        let mut manual = (*s.develop_of(protected).unwrap()).clone();
        manual.color.saturation = 20.0;
        s.set_develop(protected, manual.clone(), "Manual edit").unwrap();
        let initial = s.develop_of(plain).unwrap();
        s.presets.push(Preset {
            id: "user.studio".into(),
            name: "Studio".into(),
            group: "Tests".into(),
            settings: json!({"light":{"exposure":0.8}, "optics":{"profile_vignetting":65.0}}),
            favorite: false,
            builtin: false,
        });

        let commits = s.commits();
        let recipe = json!([{"id":"light.exposure","value":-0.35},{"id":"color.saturation","value":-16.0},{"id":"grain.amount","value":12.0}]);
        let report = s.execute(COMMAND, &json!({"ids":[plain, protected], "preset":"user.studio", "styleAdjustments":recipe})).unwrap();
        assert_eq!(report["styleAdjustments"], recipe);
        assert!(report["photos"][0]["changes"].as_array().unwrap().iter().any(|change| change == "style"));
        assert_eq!(report["photos"][1]["status"], "unchanged");
        let styled = s.develop_of(plain).unwrap();
        assert_eq!(styled.light.exposure, -0.35, "an authored style overrides the preset's exposure");
        assert_eq!(styled.color.saturation, -16.0);
        assert_eq!(styled.grain.amount, 12.0);
        assert_eq!(styled.wb.mode, WbMode::Auto);
        assert_eq!(styled.optics.profile_vignetting, 65.0);
        assert_eq!(styled.crop, initial.crop);
        assert_eq!(*s.develop_of(protected).unwrap(), manual);
        assert_eq!(s.commits(), commits + 1);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(s.develop_of(plain).unwrap(), initial);
    }

    #[test]
    fn shooting_develop_rejects_invalid_style_recipes_before_editing() {
        let mut s = Session::new();
        let id = add_photo(&mut s, "portrait.jpg", true);
        let initial = s.develop_of(id).unwrap();
        for (recipe, reason) in [
            (json!([{"id":"light.exposure","value":0.2},{"id":"light.exposure","value":-0.2}]), "duplicate"),
            (json!([{"id":"light.exposure","value":6.0}]), "between"),
            (json!([{"id":"light.expsoure","value":0.2}]), "unknown recipe control"),
            (json!([{"id":"crop.angle","value":2.0}]), "geometry control"),
        ] {
            let err = s.execute(COMMAND, &json!({"ids":[id], "styleAdjustments":recipe})).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            assert_eq!(s.develop_of(id).unwrap(), initial);
        }
    }

    #[test]
    fn shooting_develop_preserves_manual_edits_and_reports_each_photo() {
        let mut s = Session::new();
        let plain = add_photo(&mut s, "plain.jpg", true);
        let edited = add_photo(&mut s, "manual.jpg", true);
        let offline = add_photo(&mut s, "missing-shooting-fixture.jpg", false);
        let mut manual = (*s.develop_of(edited).unwrap()).clone();
        manual.light.exposure = -0.8;
        manual.crop.geometry.rect = Rect::new(0.15, 0.1, 0.85, 0.9);
        s.set_develop(edited, manual.clone(), "Manual edit").unwrap();
        let initial = s.develop_of(plain).unwrap();
        s.presets.push(Preset {
            id: "user.shooting-test".into(),
            name: "Indoor Look".into(),
            group: "Tests".into(),
            settings: json!({"light":{"exposure":0.8}, "crop":{"flip_h":true}}),
            favorite: false,
            builtin: false,
        });

        let commits = s.commits();
        let report = s.execute(COMMAND, &json!({"ids": [plain, edited, offline], "preset": "INDOOR LOOK"})).unwrap();
        assert_eq!(report["counts"], json!({"selected":3,"changed":1,"unchanged":1,"skipped":0,"failed":1,"cancelled":0}));
        assert_eq!(report["photos"][0]["id"], json!(plain));
        assert_eq!(report["photos"][1]["id"], json!(edited));
        assert_eq!(report["photos"][1]["status"], "unchanged", "existing edits can still be exported");
        assert_eq!(report["photos"][2]["id"], json!(offline));
        assert_eq!(report["preset"], json!({"id":"user.shooting-test","name":"Indoor Look"}));
        assert_eq!(s.commits(), commits + 1);
        let styled = s.develop_of(plain).unwrap();
        assert_eq!(styled.light.exposure, 0.8, "the selected preset takes precedence over Auto for its exposure");
        assert_eq!(styled.wb.mode, WbMode::Auto);
        assert_eq!(styled.crop, initial.crop, "a preset cannot silently reframe a shooting");
        assert_eq!(*s.develop_of(edited).unwrap(), manual);
        let repeated = s.execute(COMMAND, &json!({"ids":[plain], "preset":"user.shooting-test", "includeEdited":true})).unwrap();
        assert_eq!(repeated["counts"]["unchanged"], 1);
        assert_eq!(s.commits(), commits + 1);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(s.develop_of(plain).unwrap(), initial);
        assert_eq!(*s.develop_of(edited).unwrap(), manual);
    }

    #[test]
    fn shooting_develop_explicit_crop_keeps_other_edits_and_rejects_stale_or_cancelled_work() {
        let mut s = Session::new();
        let id = add_photo(&mut s, "crop.jpg", true);
        let mut manual = (*s.develop_of(id).unwrap()).clone();
        manual.light.exposure = 0.9;
        manual.crop.geometry.rect = Rect::new(0.05, 0.1, 0.95, 0.9);
        s.set_develop(id, manual.clone(), "Manual edit").unwrap();
        let params = json!({"ids":[id], "crops":[{"id":id,"rect":[0.15,0.2,0.8,0.85]}]});

        let cancelled = prepare(&mut s, &params).unwrap().run(|done, _, _| done == 0).apply(&mut s).unwrap();
        assert_eq!(cancelled["counts"]["cancelled"], 1);
        assert_eq!(*s.develop_of(id).unwrap(), manual);

        let stale = prepare(&mut s, &params).unwrap().run(|_, _, _| true);
        manual.light.exposure = 1.3;
        s.set_develop(id, manual.clone(), "A newer edit").unwrap();
        assert_eq!(stale.apply(&mut s).unwrap()["counts"]["skipped"], 1);
        assert_eq!(*s.develop_of(id).unwrap(), manual);

        assert_eq!(s.execute(COMMAND, &params).unwrap()["photos"][0]["changes"], json!(["crop"]));
        let now = s.develop_of(id).unwrap();
        assert_eq!(now.light, manual.light);
        assert_eq!(now.crop.geometry.rect, Rect::new(0.15, 0.2, 0.8, 0.85));
        assert!(s.execute(COMMAND, &json!({"ids":[id],"crops":[{"id":id,"rect":[-0.1,0.0,0.8,0.8]}]})).is_err());
        assert_eq!(s.develop_of(id).unwrap(), now);
    }
}
