//! The agent's creative brief and exact visual selection for the current shooting session.

use std::collections::{BTreeMap, BTreeSet};

use lightcraft_engine::catalog::PhotoId;
use lightcraft_engine::shooting_develop::{style_controls, validate_style_adjustments};
use serde_json::{Map, Value, json};

use super::{LastBatch, MAX_PHOTOS, Shooting, parse_ids, rows, with_context};
use crate::tools::tool;

pub(super) fn definitions(ids: &Value) -> [Value; 2] {
    let short_text = json!({"type":"string","minLength":1,"maxLength":120});
    let text = json!({"type":"string","minLength":1,"maxLength":1600});
    [
        tool(
            "shoot_style",
            "Set the shoot's creative direction",
            "Set a free creative brief from the user's instructions or read it without arguments. The selection, editing and crop text guide your visual judgment. Supply explicit numeric adjustments to apply a consistent look after the preset and technical corrections. Use includeControls to discover supported ids and ranges. The brief is active in this session. Clear it explicitly to return to an unstyled workflow.",
            json!({"brief":{"type":"object","properties":{
                "name":short_text,"selection":text,"editing":text,"crop":text,
                "adjustments":{"type":"array","items":{"type":"object","properties":{"id":short_text,"value":{"type":"number"}},
                    "required":["id","value"],"additionalProperties":false}}},
                "required":["name","selection","editing"],"additionalProperties":false},
                "clear":{"type":"boolean"},"includeControls":{"type":"boolean"}}),
            &[],
        ),
        tool(
            "shoot_select",
            "Record your visual selection",
            "Record the exact ordered keeper ids after visually reviewing the shoot against the brief. Optionally explain the set and record individual decisions for photos in the latest assessment or import. Use shoot_report stage=select to inspect this selection and shoot_develop selection=curated to develop it.",
            json!({"ids":ids,"rationale":text,"decisions":{"type":"array","maxItems":MAX_PHOTOS,"items":{"type":"object",
                "properties":{"id":{"type":"integer","minimum":1},"reason":text},"required":["id","reason"],"additionalProperties":false}}}),
            &["ids"],
        ),
    ]
}

impl Shooting {
    pub(super) fn set_style(&mut self, args: &Value) -> Result<Value, String> {
        let brief = args.get("brief");
        let clear = args["clear"] == true;
        if clear && brief.is_some() {
            return Err("pass a brief or clear the active style".into());
        }
        if clear || brief.is_some() {
            let next = brief.map(normalize_brief).transpose()?;
            if self.style != next {
                let selection_changed = self.style.as_ref().map(|brief| &brief["selection"]) != next.as_ref().map(|brief| &brief["selection"]);
                self.style = next;
                if selection_changed {
                    self.batches.remove("select");
                } else if let (Some(style), Some(selection)) = (&self.style, self.batches.get_mut("select")) {
                    selection.context.get_or_insert_with(|| json!({}))["style"] = style.clone();
                }
                self.batches.remove("develop");
            }
        }
        let mut result = json!({"style":self.style});
        if args["includeControls"] == true {
            result["controls"] = style_controls();
        }
        Ok(result)
    }

    pub(super) fn curate(&mut self, args: &Value) -> Result<Value, String> {
        let keepers = parse_ids(&args["ids"], "ids")?;
        for &id in &keepers {
            let photo = self.input_photo(id)?;
            if photo.is_video() {
                return Err(format!("photo {id} is a video; select a still photo"));
            }
        }
        let candidate_batch = self.batches.get("assess").or_else(|| self.batches.get("import"));
        let candidates: Vec<_> = match candidate_batch {
            Some(batch) => batch.rows.iter().filter_map(|row| row["id"].as_u64()).collect(),
            None => keepers.clone(),
        };
        let candidates_set: BTreeSet<_> = candidates.iter().copied().collect();
        if let Some(id) = keepers.iter().find(|id| !candidates_set.contains(id)) {
            return Err(format!("photo {id} was outside the latest assessment or import; assess the complete candidate set first"));
        }
        let mut reasons = BTreeMap::new();
        for decision in rows(args, "decisions") {
            let id = decision["id"].as_u64().ok_or("an individual decision needs a photo id")?;
            let reason = required_text(decision["reason"].as_str().unwrap_or_default(), "decision reason")?;
            if !candidates_set.contains(&id) {
                return Err(format!("decision for photo {id} is outside the latest shooting candidates"));
            }
            if reasons.insert(id, reason).is_some() {
                return Err(format!("photo {id} has more than one decision"));
            }
        }

        let mut photos = Vec::with_capacity(candidates.len());
        for (index, &id) in keepers.iter().enumerate() {
            let mut row = self.curation_row(id, "selected", reasons.get(&id).copied());
            row["position"] = json!(index + 1);
            photos.push(row);
        }
        let mut seen: BTreeSet<_> = keepers.iter().copied().collect();
        for id in candidates.into_iter().filter(|&id| seen.insert(id)) {
            photos.push(self.curation_row(id, "omitted", reasons.get(&id).copied()));
        }
        let rationale = args["rationale"].as_str().map(|s| required_text(s, "selection rationale")).transpose()?;
        let context = self.style_context(rationale);
        let summary = with_context(
            json!({"stage":"select","total":photos.len(),"selected":keepers.len(),"omitted":photos.len()-keepers.len()}),
            context.as_ref(),
        );
        self.batches.remove("develop");
        self.batches.insert("select", LastBatch { rows: photos, selection: keepers, context });
        Ok(summary)
    }

    pub(super) fn style_context(&self, rationale: Option<&str>) -> Option<Value> {
        let mut data = Map::new();
        if let Some(style) = &self.style {
            data.insert("style".into(), style.clone());
        }
        if let Some(rationale) = rationale {
            data.insert("rationale".into(), json!(rationale));
        }
        (!data.is_empty()).then_some(Value::Object(data))
    }

    fn curation_row(&self, id: u64, status: &str, reason: Option<&str>) -> Value {
        let filename = self.session.catalog.photo(PhotoId(id)).map(|p| p.file_name.as_str());
        let mut row = json!({"id":id,"filename":filename,"status":status});
        if let Some(reason) = reason {
            row["reason"] = json!(reason);
        }
        row
    }
}

fn normalize_brief(brief: &Value) -> Result<Value, String> {
    let mut normalized = brief.clone();
    for key in ["name", "selection", "editing", "crop"] {
        if let Some(text) = brief.get(key).and_then(Value::as_str) {
            normalized[key] = json!(required_text(text, key)?);
        }
    }
    if let Some(adjustments) = brief.get("adjustments") {
        validate_style_adjustments(adjustments).map_err(|error| error.to_string())?;
    }
    Ok(normalized)
}

fn required_text<'a>(text: &'a str, field: &str) -> Result<&'a str, String> {
    let text = text.trim();
    if text.is_empty() { Err(format!("{field} needs non-blank text")) } else { Ok(text) }
}
