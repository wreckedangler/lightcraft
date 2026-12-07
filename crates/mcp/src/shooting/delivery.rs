use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use lightcraft_engine::catalog::{PhotoId, Source, safe_file};
use lightcraft_engine::export::{self, Conflict, Destination, ExportFormat, ExportOptions};
use serde_json::{Value, json};

use super::{LastBatch, Shooting, advance, count_rows, with_context};

/// Checkpoint regularly without making the export wait on writing a full JSON manifest after
/// every image. The initial manifest accounts for every ID even if the process is terminated.
const CHECKPOINT_PHOTOS: usize = 48;

impl Shooting {
    pub(super) fn export(&mut self, args: &Value) -> Result<Value, String> {
        let ids = self.ids_for(args, &[("developed", "develop")])?;
        let context = if args["selection"] == "developed" { self.batches.get("develop").and_then(|batch| batch.context.clone()) } else { None };
        let dir = self.scope.write_dir(Path::new(args["dir"].as_str().unwrap_or("Export")))?;
        if dir.starts_with(&self.library) {
            return Err("exports need a folder outside the shooting catalog".into());
        }
        let destination = Destination { dir: dir.to_str().ok_or("output path is not valid UTF-8")?.into(), exact: None };
        let format = args["format"].as_str().and_then(ExportFormat::parse).unwrap_or(ExportFormat::Jpeg);
        let options = ExportOptions {
            format,
            quality: args["quality"].as_u64().unwrap_or(95) as u8,
            resize: None,
            conflict: Conflict::Unique,
            ..ExportOptions::default()
        };
        let n = ids.len();
        let mut photos: Vec<_> = ids
            .iter()
            .map(|&id| {
                let photo = self.session.catalog.photo(PhotoId(id));
                let filename = photo.map(|p| p.file_name.as_str());
                let source = photo.and_then(|p| match &p.source {
                    Source::File { path } => Some(path.as_str()),
                    Source::Demo { .. } => None,
                });
                match self.input_photo(id) {
                    Ok(_) => {
                        json!({"id":id,"filename":filename,"source":source,"status":"unattempted","reason":"export result has not been confirmed in this report"})
                    }
                    Err(error) => json!({"id":id,"filename":filename,"source":source,"status":"failed","error":error}),
                }
            })
            .collect();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis();
        let mut names = (0..1000).map(|i| dir.join(format!("lightcraft-shoot-report-{now}-{}-{i}.json", std::process::id())));
        let header = with_context(json!({"version":1,"directory":destination.dir,"format":format,"selected":n}), context.as_ref());
        let initial = report("running", &header, &photos);
        let manifest =
            safe_file::write_new_unique(&mut names, &initial).map_err(|e| format!("could not create an export report in {}: {e}", dir.display()))?;

        let mut cancelled = false;
        let mut checkpoint_error = None;
        for start in (0..n).step_by(CHECKPOINT_PHOTOS) {
            let end = (start + CHECKPOINT_PHOTOS).min(n);
            let chunk = &mut photos[start..end];
            let ready: Vec<_> =
                chunk.iter().enumerate().filter_map(|(i, r)| (r["status"] == "unattempted").then(|| (i, PhotoId(ids[start + i])))).collect();
            let eligible: Vec<_> = ready.iter().map(|&(_, id)| id).collect();
            let prepared = export::prepare_batch_for_report(&mut self.session, &eligible, &options);
            let scope = &self.scope;
            let progress = &mut self.progress;
            let written = prepared.and_then(|tasks| {
                export::run_batch_serial(
                    tasks,
                    &options,
                    &destination,
                    &mut |path, bytes| {
                        let target = Path::new(path);
                        let parent = target.parent().ok_or("missing export parent folder")?;
                        if scope.write_dir(parent)? != dir {
                            return Err("export target escaped the chosen output folder".into());
                        }
                        let name = target.file_name().ok_or("missing export filename")?;
                        let target = dir.join(name);
                        safe_file::write_new(&target, bytes).map_err(|e| format!("{}: {e}", target.display()))
                    },
                    &|path| std::fs::symlink_metadata(path).is_ok(),
                    false,
                    &mut |done, next| {
                        let index = ready.get(done).map_or(end, |&(i, _)| start + i);
                        let keep_going = advance(progress, index, n, next);
                        cancelled |= !keep_going;
                        keep_going
                    },
                )
            });
            match written {
                Ok(results) => {
                    for ((i, _), result) in ready.into_iter().zip(results) {
                        let row = &mut chunk[i];
                        if let Some(data) = row.as_object_mut() {
                            data.remove("reason");
                        }
                        if let Some(path) = result["path"].as_str() {
                            row["status"] = json!("written");
                            row["path"] = json!(path);
                            row["width"] = result["width"].clone();
                            row["height"] = result["height"].clone();
                            row["bytes"] = result["bytes"].clone();
                        } else {
                            row["status"] = json!("failed");
                            row["error"] = json!(result["error"].as_str().unwrap_or("the export reported no output file"));
                        }
                    }
                }
                Err(error) => {
                    for (i, _) in ready {
                        chunk[i]["status"] = json!("failed");
                        chunk[i]["error"] = json!(error);
                        if let Some(row) = chunk[i].as_object_mut() {
                            row.remove("reason");
                        }
                    }
                }
            }
            if let Err(error) = save_report(&self.scope, &dir, &manifest, "running", &header, &photos) {
                checkpoint_error = Some(error);
                break;
            }
            if cancelled {
                break;
            }
        }
        let mut pending = false;
        for row in photos.iter_mut().filter(|r| r["status"] == "unattempted") {
            pending = true;
            row["reason"] = json!(if cancelled {
                "export cancelled"
            } else if checkpoint_error.is_some() {
                "export interrupted while saving the report"
            } else {
                "export returned no result for this photo"
            });
        }
        let state = if cancelled {
            "cancelled"
        } else if checkpoint_error.is_some() || pending {
            "interrupted"
        } else {
            "finished"
        };
        let report_error = save_report(&self.scope, &dir, &manifest, state, &header, &photos).err().or(checkpoint_error);
        let counts = count_rows(&photos, "status");
        let written = counts.get("written").copied().unwrap_or(0);
        let missing: Vec<_> = photos.iter().filter(|r| r["status"] != "written").take(8).collect();
        let result = with_context(
            json!({"stage":"export","state":state,"selected":n,"written":written,"missing":n-written,"counts":counts,
                "reportPath":manifest,"reportError":report_error,"exceptions":missing}),
            context.as_ref(),
        );
        self.batches.insert("export", LastBatch { rows: photos, context, ..LastBatch::default() });
        Ok(result)
    }
}

fn save_report(scope: &super::ShootingScope, dir: &Path, manifest: &Path, state: &str, header: &Value, photos: &[Value]) -> Result<(), String> {
    if scope.write_dir(dir)? != dir {
        return Err("export report folder changed during the batch".into());
    }
    safe_file::write_atomic(manifest, &report(state, header, photos)).map_err(|e| format!("{}: {e}", manifest.display()))
}

fn report(state: &str, header: &Value, photos: &[Value]) -> Vec<u8> {
    let value = with_context(json!({"state":state,"counts":count_rows(photos, "status"),"photos":photos}), Some(header));
    value.to_string().into_bytes()
}
