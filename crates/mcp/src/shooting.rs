//! Scoped, headless workflow for selecting, developing and delivering one photo shoot.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lightcraft_engine::Session;
use lightcraft_engine::catalog::{PhotoId, Source};
use lightcraft_raster::Rgba8;
use serde_json::{Value, json};

use crate::shooting_scope::ShootingScope;
use crate::tools::tool;
use crate::{Backend, ProgressHook, ToolResult, base64_encode, encode_image};

mod delivery;
mod style;
#[cfg(test)]
mod tests;

const MAX_PHOTOS: usize = 10_000;
const MAX_REPORT_PAGE: usize = 100;
const MAX_SHEET_PHOTOS: usize = 12;

pub(crate) const INSTRUCTIONS: &str = concat!(
    "If the user requests a style, translate their words into a free shoot_style brief: what to look for in the selection, ",
    "which edits produce that look, and how to compose crops. Check the supported style controls and supply numeric values ",
    "for the intended look. Leave per-photo exposure and white balance to the technical corrections unless the brief calls for otherwise. ",
    "Import and assess the shoot. Technical suggestions are independent of style; visually compare burst alternatives, expression, ",
    "gesture, context and composition in previews. Select the strongest set for the brief using shoot_select, then use ",
    "shoot_develop with selection=curated. Use the requested preset if supplied. You can develop a few representative frames, ",
    "inspect them and undo that trial before applying the final look to the whole selection. Keep existing edits by default. ",
    "Use an uncropped single-image preview to choose per-photo crop coordinates. Inspect the developed output, then shoot_export. ",
    "Read counts and failure details after each batch and tell the user what was left out and why. ",
    "Confirm how many keepers were actually written. A preview sent to the MCP client is visible to its model. ",
    "All file paths are scoped to the configured folders.",
);

pub(crate) fn definitions() -> Vec<Value> {
    let id = json!({"type":"integer","minimum":1});
    let ids = json!({"type":"array","items":id,"minItems":1,"maxItems":MAX_PHOTOS,"uniqueItems":true});
    let path = json!({"type":"string","minLength":1});
    let toggle = json!({"type":"boolean"});
    let mut tools = vec![
        tool(
            "shoot_import",
            "Import shoot",
            "Reference existing photos from the input folder. Lists newly imported and existing photos for this shoot. Paths are relative to the input root; omit paths to scan it.",
            json!({"paths":{"type":"array","items":path,"minItems":1,"maxItems":MAX_PHOTOS}}),
            &[],
        ),
        tool(
            "shoot_assess",
            "Assess the shoot",
            "Check technical quality, compare near-duplicates and suggest keepers. Omit ids to assess the last import. Use shoot_report to page through the results and verify them visually.",
            json!({"ids":ids,"burstGap":{"type":"number"},"similarity":{"type":"number"}}),
            &[],
        ),
        tool(
            "shoot_report",
            "Read batch details",
            "Read one page of the latest batch. For assessment you can filter by recommendation or by burst group. Export rows contain each path or failure reason.",
            json!({"stage":{"type":"string","enum":["import","assess","select","develop","export"]},
                "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":MAX_REPORT_PAGE},
                "status":{"type":"string"},"group":{"type":"integer","minimum":1}}),
            &["stage"],
        ),
        tool(
            "shoot_preview",
            "Review photos",
            "Return a contact sheet in request order, with one-based row and column for each id. For difficult focus or expression decisions, request one photo at up to 1800 px. Set uncropped=true for normalized crop coordinates.",
            json!({"ids":{"type":"array","items":id,"minItems":1,"maxItems":MAX_SHEET_PHOTOS,"uniqueItems":true},
                "maxSide":{"type":"integer","minimum":256,"maximum":1800},"uncropped":toggle}),
            &["ids"],
        ),
        tool(
            "shoot_presets",
            "Find develop presets",
            "List available creative and develop presets with exact name and id. Use an id when several presets share a name.",
            json!({}),
            &[],
        ),
        tool(
            "shoot_import_preset",
            "Import a develop preset",
            "Import a LightCraft or a Lightroom develop preset from one .lcpreset, .xmp or .lrtemplate file inside the input root. Reports features that did not map.",
            json!({"path":path}),
            &["path"],
        ),
        tool(
            "shoot_develop",
            "Develop the selected photos",
            "Apply a named preset, technical corrections and the active style's numeric adjustments as one undoable catalog edit. Supply ids, selection=curated for your exact visual selection, or selection=suggested for the technical suggestions. Manual edits are protected unless includeEdited is explicitly true. Crops use normalized [left,top,right,bottom] within the oriented full image. An explicit crop takes precedence over auto leveling.",
            json!({"ids":ids,"selection":{"type":"string","enum":["suggested","curated"]},"includeIds":ids,"excludeIds":ids,"preset":{"type":"string","minLength":1},
                "autoTone":toggle,"autoWhiteBalance":toggle,"lensCorrections":toggle,"autoCrop":toggle,"includeEdited":toggle,
                "crops":{"type":"array","maxItems":MAX_PHOTOS,"items":{"type":"object","properties":{"id":id,"rect":{"type":"array",
                    "items":{"type":"number","minimum":0,"maximum":1},"minItems":4,"maxItems":4}},"required":["id","rect"],"additionalProperties":false}}}),
            &[],
        ),
        tool(
            "shoot_undo_develop",
            "Undo the last develop batch",
            "Undo the most recent develop batch in this server session. The undo is only available while that edit is still the latest catalog operation. Exported files stay available.",
            json!({}),
            &[],
        ),
        tool(
            "shoot_export",
            "Export selected photos",
            "Export full-resolution edited photos to the output root. Pass exact ids or selection=developed for the last successful develop results. Existing files get a separate name. A JSON report records every requested id, including failures and interrupted work.",
            json!({"ids":ids,"selection":{"type":"string","enum":["developed"]},"dir":path,
                "format":{"type":"string","enum":["jpeg","tiff","png"]},"quality":{"type":"integer","minimum":1,"maximum":100}}),
            &[],
        ),
    ];
    tools.extend(style::definitions(&ids));
    tools
}

#[derive(Default)]
struct LastBatch {
    rows: Vec<Value>,
    selection: Vec<u64>,
    context: Option<Value>,
}

/// A persistent catalog and a deliberately small tool surface for one shoot.
pub struct Shooting {
    scope: ShootingScope,
    library: PathBuf,
    session: Session,
    progress: Option<ProgressHook>,
    batches: BTreeMap<&'static str, LastBatch>,
    style: Option<Value>,
    can_undo_develop: bool,
}

impl Shooting {
    /// Open a dedicated shooting catalog inside an existing output root.
    pub fn open(read_root: &Path, write_root: &Path, library: &Path) -> Result<Self, String> {
        let scope = ShootingScope::new(read_root, write_root)?;
        let library = scope.write_dir(library)?;
        if library == scope.write_dir(Path::new("."))? {
            return Err("the shooting catalog must have its own subdirectory in the output root".into());
        }
        scope.validate_library(&library)?;
        let reads = scope.clone();
        let mut session = Session::new().with_system_clock().with_scoped_file_reads(move |path| reads.read(path));
        session.open_library(&library, false).map_err(|e| e.to_string())?;
        session.xmp.auto_write = false;
        for warning in session.take_library_warnings() {
            log::warn!("shooting library: {warning}");
        }
        Ok(Self { scope, library, session, progress: None, batches: BTreeMap::new(), style: None, can_undo_develop: false })
    }

    fn execute(&mut self, id: &str, params: &Value) -> Result<Value, String> {
        self.session.execute(id, params).map_err(|e| e.to_string())
    }

    fn flush_catalog(&mut self) -> Result<(), String> {
        self.session.flush_log().map_err(|e| e.to_string())
    }

    fn input_photo(&self, id: u64) -> Result<&lightcraft_engine::catalog::Photo, String> {
        let photo = self.session.catalog.photo(PhotoId(id)).ok_or_else(|| format!("unknown photo id {id}"))?;
        if photo.deleted || photo.local {
            return Err("photo is outside the active shooting catalog".into());
        }
        let Source::File { path } = &photo.source else { return Err("photo has no original file".into()) };
        self.scope.read(Path::new(path))?;
        Ok(photo)
    }

    fn import(&mut self, args: &Value) -> Result<Value, String> {
        let paths = args.get("paths").and_then(Value::as_array);
        let mut files = BTreeSet::new();
        for path in paths.into_iter().flatten().filter_map(Value::as_str).chain(paths.is_none().then_some(".")) {
            files.extend(self.scope.scan(Path::new(path))?);
            if files.len() > MAX_PHOTOS {
                return Err(format!("more than {MAX_PHOTOS} photos in one import"));
            }
        }
        if files.is_empty() {
            return Err("no supported photos found in the requested input paths".into());
        }
        let paths: Vec<_> = files.iter().map(|p| p.to_str().ok_or("a file path is not valid UTF-8")).collect::<Result<_, _>>()?;
        let native = self.execute("library.import", &json!({"paths":paths,"mode":"add","onDeleted":"skip"}))?;
        if native["imported"].as_array().is_some_and(|ids| !ids.is_empty()) {
            self.can_undo_develop = false;
        }
        self.flush_catalog()?;

        let added: BTreeSet<_> = rows(&native, "imported").iter().filter_map(Value::as_u64).collect();
        let known: BTreeMap<_, _> = self
            .session
            .catalog
            .photos()
            .filter(|p| !p.deleted && !p.local)
            .filter_map(|p| match &p.source {
                Source::File { path } => Some((Path::new(path), p.id.0)),
                Source::Demo { .. } => None,
            })
            .collect();
        let duplicate: BTreeMap<_, _> = rows(&native, "duplicates").iter().filter_map(|v| Some((v.get("path")?.as_str()?, v))).collect();
        let failed: BTreeMap<_, _> = rows(&native, "failed").iter().filter_map(|v| Some((v.get(0)?.as_str()?, v.get(1)?.as_str()?))).collect();
        let warnings: BTreeMap<_, Vec<_>> = rows(&native, "warnings").iter().fold(BTreeMap::new(), |mut by_path, warning| {
            if let Some(path) = warning.get("path").and_then(Value::as_str) {
                by_path.entry(path).or_default().push(warning);
            }
            by_path
        });
        let mut selection = Vec::new();
        let mut report = Vec::with_capacity(files.len());
        for (path, name) in files.iter().zip(paths) {
            let mut row = if let Some(error) = failed.get(name) {
                json!({"path":name,"status":"failed","reason":error})
            } else if let Some(&id) = known.get(path.as_path()) {
                selection.push(id);
                json!({"path":name,"id":id,"status":if added.contains(&id) {"imported"} else {"existing"}})
            } else if let Some(d) = duplicate.get(name) {
                json!({"path":name,"status":"duplicate","reason":d["reason"],"existing":d["existing"],"existingDeleted":d["existingDeleted"]})
            } else {
                json!({"path":name,"status":"failed","reason":"file has no active photo after import"})
            };
            if let Some(warnings) = warnings.get(name) {
                row["warnings"] = json!(warnings);
            }
            report.push(row);
        }
        self.batches.remove("assess");
        self.batches.remove("select");
        self.batches.remove("develop");
        let counts = count_rows(&report, "status");
        let exceptions: Vec<_> = report.iter().filter(|r| !matches!(r["status"].as_str(), Some("imported" | "existing"))).take(8).collect();
        let result = json!({"stage":"import","total":report.len(),"available":selection.len(),"counts":counts,"exceptions":exceptions});
        self.batches.insert("import", LastBatch { rows: report, selection, ..LastBatch::default() });
        Ok(result)
    }

    fn assess(&mut self, args: &Value) -> Result<Value, String> {
        let ids = match args.get("ids") {
            Some(ids) => parse_ids(ids, "ids")?,
            None => self.selection("import")?,
        };
        let (valid, mut unavailable) = self.partition(&ids, "recommendation", "unavailable");
        let mut options = args.clone();
        options["ids"] = json!(valid);
        let mut result = if valid.is_empty() {
            json!({"photos":[],"cancelled":false})
        } else {
            let plan = lightcraft_engine::shooting::prepare(&mut self.session, &options).map_err(|e| e.to_string())?;
            let progress = &mut self.progress;
            serde_json::to_value(plan.run(|done, total, next| advance(progress, done, total, next))).map_err(|e| e.to_string())?
        };
        let mut photos = take_rows(&mut result, "photos");
        photos.append(&mut unavailable);
        let photos = restore_order(&ids, photos);
        let cancelled = result["cancelled"].as_bool().unwrap_or(false);
        let selection: Vec<_> = photos.iter().filter(|r| !cancelled && r["recommendation"] == "keep").filter_map(|r| r["id"].as_u64()).collect();
        let counts = count_rows(&photos, "recommendation");
        let assessed = result["assessed"].as_u64().unwrap_or(0) as usize;
        let unattempted = result["unattempted"].as_u64().unwrap_or(0) as usize;
        let groups = result["groups"].as_u64().unwrap_or(0);
        let summary = json!({"stage":"assess","total":ids.len(),"assessed":assessed,"suggested":selection.len(),"groups":groups,
            "failed":ids.len().saturating_sub(assessed+unattempted),"unattempted":unattempted,"cancelled":cancelled,"counts":counts});
        self.batches.remove("develop");
        self.batches.insert("assess", LastBatch { rows: photos, selection, ..LastBatch::default() });
        Ok(summary)
    }

    fn develop(&mut self, args: &Value) -> Result<Value, String> {
        let curated = args["selection"] == "curated";
        if curated && (args.get("includeIds").is_some() || args.get("excludeIds").is_some()) {
            return Err("update the curated selection with shoot_select before developing it, or use explicit ids".into());
        }
        let ids = self.ids_for(args, &[("suggested", "assess"), ("curated", "select")])?;
        let (valid, mut failed) = self.partition(&ids, "status", "failed");
        let mut options = args.clone();
        for key in ["selection", "includeIds", "excludeIds"] {
            if let Some(map) = options.as_object_mut() {
                map.remove(key);
            }
        }
        options["ids"] = json!(valid);
        if let Some(adjustments) = self.style.as_ref().and_then(|brief| brief.get("adjustments")) {
            options["styleAdjustments"] = adjustments.clone();
        }
        let context = if curated { self.batches.get("select").and_then(|batch| batch.context.clone()) } else { self.style_context(None) };
        if options.get("autoCrop").is_none() {
            options["autoCrop"] = json!(true);
        }
        if let Some(crops) = options.get_mut("crops").and_then(Value::as_array_mut) {
            let selected: BTreeSet<_> = ids.iter().copied().collect();
            if crops.iter().any(|r| !r["id"].as_u64().is_some_and(|id| selected.contains(&id))) {
                return Err("each crop must refer to a selected photo".into());
            }
            let inaccessible: BTreeSet<_> = failed.iter().filter_map(|r| r["id"].as_u64()).collect();
            crops.retain(|r| !r["id"].as_u64().is_some_and(|id| inaccessible.contains(&id)));
        }
        let mut result = if valid.is_empty() {
            json!({"photos":[]})
        } else {
            let plan = lightcraft_engine::shooting_develop::prepare(&mut self.session, &options).map_err(|e| e.to_string())?;
            let progress = &mut self.progress;
            let completed = plan.run(|done, total, next| advance(progress, done, total, next));
            completed.apply(&mut self.session).map_err(|e| e.to_string())?
        };
        let mut photos = take_rows(&mut result, "photos");
        photos.append(&mut failed);
        let photos = restore_order(&ids, photos);
        let counts = count_rows(&photos, "status");
        if counts.get("changed").copied().unwrap_or(0) > 0 {
            self.can_undo_develop = true;
            self.flush_catalog()?;
        }
        let cancelled = result["cancelled"].as_bool().unwrap_or(false);
        let selection: Vec<_> = photos
            .iter()
            .filter(|r| !cancelled && matches!(r["status"].as_str(), Some("changed" | "unchanged")))
            .filter_map(|r| r["id"].as_u64())
            .collect();
        let exceptions: Vec<_> = photos.iter().filter(|r| !matches!(r["status"].as_str(), Some("changed" | "unchanged"))).take(8).collect();
        let result = with_context(
            json!({"stage":"develop","total":photos.len(),"readyToExport":selection.len(),"counts":counts,"exceptions":exceptions,
            "preset":result["preset"],"cancelled":cancelled,"canUndo":self.can_undo_develop}),
            context.as_ref(),
        );
        self.batches.insert("develop", LastBatch { rows: photos, selection, context });
        Ok(result)
    }

    fn undo_develop(&mut self) -> Result<Value, String> {
        if !self.can_undo_develop {
            return Err("there is no shooting develop batch that can be undone in this session".into());
        }
        let result = self.execute("edit.undo", &json!({}))?;
        self.can_undo_develop = false;
        self.batches.remove("develop");
        self.flush_catalog()?;
        Ok(result)
    }

    fn preview(&mut self, args: &Value) -> Result<ToolResult, String> {
        let ids = parse_ids(&args["ids"], "ids")?;
        let uncropped = args["uncropped"].as_bool().unwrap_or(false);
        let columns = ids.len().min(3);
        let edge = args["maxSide"].as_u64().map_or(if ids.len() == 1 { 1400 } else { 400 }, |n| n as usize);
        let edge = if ids.len() == 1 { edge } else { edge.min(480) };
        let dim = edge + 8;
        let mut sheet = (ids.len() > 1).then(|| Rgba8::from_fn(columns * dim, ids.len().div_ceil(columns) * dim, |_, _| [37, 37, 37, 255]));
        let mut images = Vec::new();
        let mut single = None;
        let mut rendered_count = 0;
        for (i, id) in ids.into_iter().enumerate() {
            let (col, row) = (i % columns, i / columns);
            let mut record = json!({"id":id,"row":row+1,"column":col+1});
            let rendered = self
                .input_photo(id)
                .map(|p| {
                    record["filename"] = json!(p.file_name);
                    record["crop"] = json!(p.develop.crop);
                })
                .and_then(|()| {
                    self.session
                        .render_job(PhotoId(id), edge, edge, false, !uncropped)
                        .ok_or_else(|| format!("no render for photo {id}"))?
                        .run()
                        .rendered
                });
            match rendered {
                Ok(rendered) => {
                    let img = rendered.image;
                    if img.width > dim || img.height > dim {
                        record["error"] = json!("the preview exceeded its requested size");
                        images.push(record);
                        continue;
                    }
                    record["width"] = json!(img.width);
                    record["height"] = json!(img.height);
                    rendered_count += 1;
                    if let Some(sheet) = sheet.as_mut() {
                        let x = col * dim + dim.saturating_sub(img.width) / 2;
                        let y = row * dim + dim.saturating_sub(img.height) / 2;
                        for offset in 0..img.height {
                            sheet.row_mut(y + offset)[x..x + img.width].copy_from_slice(img.row(offset));
                        }
                    } else {
                        single = Some(img);
                    }
                }
                Err(error) => record["error"] = json!(error),
            }
            images.push(record);
        }
        let mut result = ToolResult::json(json!({"photos":images,"columns":columns,"rendered":rendered_count,"uncropped":uncropped}));
        if let Some(img) = single.or(sheet).filter(|_| rendered_count != 0) {
            let jpeg = encode_image("jpg", &img, 92)?;
            result.content.push(json!({"type":"image","mimeType":"image/jpeg","data":base64_encode(&jpeg)}));
        }
        Ok(result)
    }

    fn presets(&self) -> Value {
        json!({"presets": self.session.presets.iter().map(|p| json!({"id":p.id,"name":p.name,"group":p.group,"builtin":p.builtin})).collect::<Vec<_>>()})
    }

    fn import_preset(&mut self, args: &Value) -> Result<Value, String> {
        let path = self.scope.read(Path::new(args["path"].as_str().ok_or("expected a preset path")?))?;
        let extension = path.extension().and_then(|v| v.to_str()).unwrap_or_default().to_ascii_lowercase();
        if !path.is_file() || !matches!(extension.as_str(), "lcpreset" | "xmp" | "lrtemplate") {
            return Err("expected a .lcpreset, .xmp or .lrtemplate file in the input root".into());
        }
        let path = path.to_str().ok_or("preset path is not valid UTF-8")?;
        self.execute("preset.import", &json!({"paths":[path]}))
    }

    fn page(&self, args: &Value) -> Result<Value, String> {
        let stage = args["stage"].as_str().ok_or("expected a report stage")?;
        let batch = self.batches.get(stage).ok_or_else(|| format!("no {stage} batch in this session"))?;
        let offset = args["offset"].as_u64().map_or(0, |n| n.min(MAX_PHOTOS as u64) as usize);
        let limit = args["limit"].as_u64().map_or(50, |n| n as usize);
        let status = args["status"].as_str();
        let group = args["group"].as_u64();
        let matches = |r: &&Value| {
            status.is_none_or(|s| r[if stage == "assess" { "recommendation" } else { "status" }].as_str() == Some(s))
                && group.is_none_or(|g| r["group"].as_u64() == Some(g))
        };
        let total = batch.rows.iter().filter(matches).count();
        let page: Vec<_> = batch.rows.iter().filter(matches).skip(offset).take(limit).collect();
        Ok(with_context(
            json!({"stage":stage,"total":total,"offset":offset,"photos":page,"nextOffset":(offset+page.len()<total).then_some(offset+page.len())}),
            batch.context.as_ref(),
        ))
    }

    fn selection(&self, stage: &str) -> Result<Vec<u64>, String> {
        self.batches.get(stage).map(|b| b.selection.clone()).ok_or_else(|| format!("run the {stage} stage first or supply explicit ids"))
    }

    fn ids_for(&self, args: &Value, modes: &[(&str, &str)]) -> Result<Vec<u64>, String> {
        let mut ids = match (args.get("ids"), args["selection"].as_str()) {
            (Some(ids), None) => parse_ids(ids, "ids")?,
            (None, Some(name)) => {
                let (_, stage) = modes.iter().find(|(mode, _)| *mode == name).ok_or_else(|| format!("unknown selection {name}"))?;
                self.selection(stage)?
            }
            _ => {
                let choices = modes.iter().map(|(mode, _)| *mode).collect::<Vec<_>>().join(" or ");
                return Err(format!("pass either ids or a selection ({choices})"));
            }
        };
        if let Some(include) = args.get("includeIds") {
            let mut seen: BTreeSet<_> = ids.iter().copied().collect();
            ids.extend(parse_ids(include, "includeIds")?.into_iter().filter(|id| seen.insert(*id)));
        }
        if let Some(exclude) = args.get("excludeIds") {
            let removed: BTreeSet<_> = parse_ids(exclude, "excludeIds")?.into_iter().collect();
            ids.retain(|id| !removed.contains(id));
        }
        if ids.is_empty() || ids.len() > MAX_PHOTOS {
            return Err(format!("select between 1 and {MAX_PHOTOS} photos"));
        }
        Ok(ids)
    }

    fn partition(&self, ids: &[u64], class: &str, unavailable: &str) -> (Vec<u64>, Vec<Value>) {
        let (mut valid, mut failed) = (Vec::new(), Vec::new());
        for &id in ids {
            match self.input_photo(id) {
                Ok(_) => valid.push(id),
                Err(error) => {
                    let name = self.session.catalog.photo(PhotoId(id)).map(|p| p.file_name.as_str());
                    failed.push(json!({"id":id,"filename":name,(class):unavailable,"error":error,"reason":error}));
                }
            }
        }
        (valid, failed)
    }
}

impl Drop for Shooting {
    fn drop(&mut self) {
        if let Err(error) = self.session.close_library() {
            log::error!("shooting library: {error}");
        }
    }
}

impl Backend for Shooting {
    fn call(&mut self, _method: &str, _params: Value) -> Result<Value, String> {
        Err("generic commands are unavailable in the shooting server".into())
    }
    fn has_ui(&self) -> bool {
        false
    }
    fn describe(&self) -> String {
        "scoped shooting".into()
    }
    fn shooting_only(&self) -> bool {
        true
    }
    fn set_progress(&mut self, hook: Option<ProgressHook>) {
        self.progress = hook;
    }
    fn shoot(&mut self, name: &str, args: &Value) -> ToolResult {
        let mut call = || {
            let definition = definitions().into_iter().find(|d| d["name"] == name).ok_or_else(|| format!("unknown shooting tool {name}"))?;
            let args = if args.is_null() { json!({}) } else { args.clone() };
            validate(&definition["inputSchema"], &args, name)?;
            let result = match name {
                "shoot_import" => self.import(&args)?,
                "shoot_assess" => self.assess(&args)?,
                "shoot_report" => self.page(&args)?,
                "shoot_style" => self.set_style(&args)?,
                "shoot_select" => self.curate(&args)?,
                "shoot_preview" => return self.preview(&args),
                "shoot_presets" => self.presets(),
                "shoot_import_preset" => self.import_preset(&args)?,
                "shoot_develop" => self.develop(&args)?,
                "shoot_undo_develop" => self.undo_develop()?,
                "shoot_export" => self.export(&args)?,
                _ => return Err(format!("unknown shooting tool {name}")),
            };
            Ok(ToolResult::json(result))
        };
        call().unwrap_or_else(ToolResult::error)
    }
}

fn validate(schema: &Value, value: &Value, field: &str) -> Result<(), String> {
    let invalid = || format!("invalid {field}, expected {}", schema["type"].as_str().unwrap_or("value"));
    match schema["type"].as_str() {
        Some("object") => {
            let values = value.as_object().ok_or_else(invalid)?;
            for key in rows(schema, "required").iter().filter_map(Value::as_str) {
                if !values.contains_key(key) {
                    return Err(format!("missing {field}.{key}"));
                }
            }
            for (key, value) in values {
                let item = schema["properties"].get(key).ok_or_else(|| format!("unexpected {field}.{key}"))?;
                validate(item, value, &format!("{field}.{key}"))?;
            }
        }
        Some("array") => {
            let values = value.as_array().ok_or_else(invalid)?;
            if !(schema["minItems"].as_u64().unwrap_or(0)..=schema["maxItems"].as_u64().unwrap_or(u64::MAX)).contains(&(values.len() as u64)) {
                return Err(format!("invalid item count for {field}"));
            }
            for value in values {
                validate(&schema["items"], value, field)?;
            }
        }
        Some("number" | "integer") => {
            let n = value.as_f64().filter(|_| schema["type"] != "integer" || value.as_u64().is_some()).ok_or_else(invalid)?;
            if n < schema["minimum"].as_f64().unwrap_or(f64::MIN) || n > schema["maximum"].as_f64().unwrap_or(f64::MAX) {
                return Err(format!("{field} is outside its allowed range"));
            }
        }
        Some("string") => {
            let s = value.as_str().ok_or_else(invalid)?;
            let n = s.chars().count() as u64;
            if n < schema["minLength"].as_u64().unwrap_or(0)
                || n > schema["maxLength"].as_u64().unwrap_or(u64::MAX)
                || (schema["enum"].is_array() && !rows(schema, "enum").contains(value))
            {
                return Err(format!("invalid value for {field}"));
            }
        }
        Some("boolean") if !value.is_boolean() => return Err(invalid()),
        _ => {}
    }
    Ok(())
}

fn with_context(mut result: Value, context: Option<&Value>) -> Value {
    if let (Some(result), Some(context)) = (result.as_object_mut(), context.and_then(Value::as_object)) {
        result.extend(context.clone());
    }
    result
}

fn parse_ids(value: &Value, field: &str) -> Result<Vec<u64>, String> {
    let ids: Vec<_> = value.as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
    if ids.is_empty() || ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(format!("{field} must contain unique photo ids"));
    }
    Ok(ids)
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

fn take_rows(value: &mut Value, key: &str) -> Vec<Value> {
    match value[key].take() {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    }
}

fn count_rows(rows: &[Value], key: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in rows {
        *counts.entry(row[key].as_str().unwrap_or("unknown").to_string()).or_insert(0) += 1;
    }
    counts
}

fn restore_order(ids: &[u64], rows: Vec<Value>) -> Vec<Value> {
    let mut by_id: BTreeMap<_, _> = rows.into_iter().filter_map(|row| Some((row["id"].as_u64()?, row))).collect();
    ids.iter()
        .map(|id| {
            by_id
                .remove(id)
                .unwrap_or_else(|| json!({"id":id,"status":"failed","recommendation":"unavailable","error":"no result returned for this photo"}))
        })
        .collect()
}

fn advance(progress: &mut Option<ProgressHook>, done: usize, total: usize, next: &str) -> bool {
    progress.as_mut().is_none_or(|hook| hook(done, total, next))
}
