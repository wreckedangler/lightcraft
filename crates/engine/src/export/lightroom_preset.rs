//! Lightroom Classic Export presets, mapped from the public Lightroom Classic SDK's built-in
//! export property keys. A template is data and has no executable actions here.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{ExportFormat, ExportPreset};
use crate::preset_import::{Lua, parse_lua};

pub(crate) const MAX_BYTES: u64 = 1 << 20;

pub(crate) fn read(path: &Path, bytes: &[u8]) -> Result<(ExportPreset, Vec<&'static str>), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "The preset file is not UTF-8")?;
    let root = parse_lua(text.trim_start_matches('\u{feff}'))?;
    if root.get("type").and_then(Lua::str) != Some("Export") {
        return Err("This is not a Lightroom Classic export preset".into());
    }
    let settings = root.get("value").ok_or("The preset has no export settings")?;
    let format_name = setting(settings, "LR_format").and_then(Lua::str).ok_or("The preset has no output format")?;
    let format = ExportFormat::parse(format_name).ok_or_else(|| format!("Unsupported export format: {format_name}"))?;
    let name = ["title", "internalName"]
        .into_iter()
        .filter_map(|key| root.get(key).and_then(Lua::str))
        .map(|name| name.strip_prefix("$$$/").and_then(|s| s.split_once('=')).map_or(name, |(_, title)| title).trim())
        .find(|name| !name.is_empty())
        .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("Imported Export Preset");
    let mut m = Mapping { settings, params: Map::new(), omitted: BTreeSet::new() };
    m.params.insert("format".into(), json!(format));
    m.params.insert("longEdge".into(), json!(0));
    if format.is_rendered() {
        m.image_settings(format);
        m.size_settings();
    }
    m.metadata_settings();
    m.naming_settings();
    m.omit_if(m.text("LR_collisionHandling").is_some_and(|s| matches!(s, "overwrite" | "skip")), "Existing-file policy");
    m.omit_if(
        m.get("LR_export_destinationPathPrefix").and_then(Lua::str).is_some_and(|s| !s.is_empty())
            || m.text("LR_export_destinationType").is_some_and(|s| !matches!(s, "chooseFolderLater" | "ask")),
        "Destination folder",
    );
    if m.flag("LR_export_useSubfolder") {
        m.copy("LR_export_destinationPathSuffix", "subfolder", "Subfolder", |v| {
            v.str().filter(|s| !s.is_empty() && !s.contains(['{', '}']) && super::clean_subfolder(s) == *s).map(|s| json!(s))
        });
    }
    m.omit_if(m.flag("LR_useWatermark") || m.flag("LR_watermarkingOn"), "Watermark");
    m.omit_if(m.flag("LR_reimportExportedPhoto"), "Reimport exported photos");
    m.omit_if(m.flag("LR_includeVideoFiles"), "Video export");
    m.omit_if(
        m.text("LR_exportServiceProvider").is_some_and(|s| !s.is_empty() && s != "com.adobe.ag.export.file")
            || m.text("LR_export_postProcessing").is_some_and(|s| !s.is_empty() && s != "doNothing")
            || ["LR_exportFilters", "LR_exportFiltersFromThisPlugin"]
                .into_iter()
                .any(|key| m.get(key).is_some_and(|v| matches!(v, Lua::Table(items, fields) if !items.is_empty() || !fields.is_empty()))),
        "Export plug-ins and actions",
    );
    if format == ExportFormat::Dng {
        m.omit_if(
            m.text("LR_DNG_conversionMethod").is_some_and(|s| s != "preserveRAW")
                || m.flag("LR_DNG_embedRAW")
                || m.flag("LR_DNG_lossyCompression")
                || m.get("LR_DNG_previewSize").is_some()
                || m.get("LR_DNG_compatibility").is_some()
                || m.get("LR_DNG_compatability").is_some(),
            "Adobe DNG options",
        );
    }
    Ok((ExportPreset { name: name.into(), params: Value::Object(m.params) }, m.omitted.into_iter().collect()))
}

struct Mapping<'a> {
    settings: &'a Lua,
    params: Map<String, Value>,
    omitted: BTreeSet<&'static str>,
}

impl<'a> Mapping<'a> {
    fn get(&self, key: &str) -> Option<&'a Lua> {
        setting(self.settings, key)
    }

    fn text(&self, key: &str) -> Option<&'a str> {
        self.get(key).and_then(Lua::str)
    }

    fn flag(&self, key: &str) -> bool {
        matches!(self.get(key), Some(Lua::Bool(true)))
    }

    fn omit_if(&mut self, omitted: bool, label: &'static str) {
        if omitted {
            self.omitted.insert(label);
        }
    }

    fn copy(&mut self, key: &str, target: &str, label: &'static str, convert: impl FnOnce(&Lua) -> Option<Value>) {
        match self.get(key) {
            None | Some(Lua::Nil) => {}
            Some(v) => match convert(v) {
                Some(value) => {
                    self.params.insert(target.into(), value);
                }
                None => {
                    self.omitted.insert(label);
                }
            },
        }
    }

    fn image_settings(&mut self, format: ExportFormat) {
        self.copy("LR_export_colorSpace", "colorSpace", "Color space", |v| {
            Some(json!(match v.str()?.to_ascii_lowercase().as_str() {
                "srgb" => "srgb",
                "adobergb" => "adobeRgb",
                "prophotorgb" => "proPhoto",
                "displayp3" | "display p3" => "displayP3",
                "rec2020" => "rec2020",
                _ => return None,
            }))
        });
        if let Some(space) = self.params.get("colorSpace").and_then(Value::as_str) {
            let fallback = match format {
                ExportFormat::Avif if space != "srgb" => Some("srgb"),
                ExportFormat::Jxl if matches!(space, "adobeRgb" | "proPhoto") => Some("rec2020"),
                _ => None,
            };
            if let Some(fallback) = fallback {
                self.params.insert("colorSpace".into(), json!(fallback));
                self.omitted.insert("Color space");
            }
        }
        if matches!(format, ExportFormat::Tiff | ExportFormat::Psd | ExportFormat::Png | ExportFormat::Jxl | ExportFormat::Avif) {
            self.copy("LR_export_bitDepth", "bitDepth", "Bit depth", |v| {
                let n = number(v)?;
                super::ExportOptions::bit_depths(format).iter().any(|(depth, _)| f64::from(*depth) == n).then(|| json!(n as u8))
            });
        }
        if format == ExportFormat::Jpeg {
            self.copy("LR_jpeg_quality", "quality", "JPEG quality", |v| {
                let n = number(v)?;
                (0.0..=1.0).contains(&n).then(|| json!((n * 100.0).round().max(1.0) as u8))
            });
            if self.flag("LR_jpeg_useLimitSize") {
                self.copy("LR_jpeg_limitSize", "limitKb", "JPEG size limit", |v| integer(v, 1, u32::MAX).map(Value::from));
            }
        }
        if format == ExportFormat::Tiff {
            let key = if self.get("LR_tiff_compressionMethod").is_some() { "LR_tiff_compressionMethod" } else { "LRtiff_compressionMethod" };
            self.copy(key, "tiffCompression", "TIFF compression", |v| {
                Some(json!(match v.str()? {
                    "compressionMethod_None" => "none",
                    "compressionMethod_LZW" => "lzw",
                    "compressionMethod_ZIP" => "zip",
                    _ => return None,
                }))
            });
        }
        if self.flag("LR_outputSharpeningOn") {
            self.copy("LR_outputSharpeningMedia", "sharpen", "Output sharpening", |v| {
                v.str().filter(|s| matches!(*s, "screen" | "matte" | "glossy")).map(|s| json!(s))
            });
            self.copy("LR_outputSharpeningLevel", "sharpenAmount", "Sharpening amount", |v| {
                Some(json!(match integer(v, 1, 3)? {
                    1 => "low",
                    2 => "standard",
                    _ => "high",
                }))
            });
        }
        self.omit_if(self.flag("LR_HDR_output") || self.flag("LR_hdrOutput"), "HDR output");
    }

    fn size_settings(&mut self) {
        let ppi = match (self.get("LR_size_resolution").and_then(number), self.text("LR_size_resolutionUnits")) {
            (Some(n), None | Some("inch")) => Some(n),
            (Some(n), Some("cm")) => Some(n * 2.54),
            _ => None,
        };
        if let Some(ppi) = ppi.filter(|n| (1.0..=f64::from(u16::MAX)).contains(&n.round())) {
            self.params.insert("ppi".into(), json!(ppi.round() as u16));
        } else {
            self.omit_if(self.get("LR_size_resolution").is_some(), "Resolution");
        }
        if !self.flag("LR_size_doConstrain") {
            return;
        }
        let scale = match self.text("LR_size_units") {
            None | Some("pixels") => Some(1.0),
            Some("inch") => ppi,
            Some("cm") => ppi.map(|n| n / 2.54),
            _ => None,
        };
        let pixels = |key| {
            let n = self.get(key).and_then(number)? * scale?;
            (1.0..=65_535.0).contains(&n.round()).then(|| n.round() as u32)
        };
        let positive = |key| self.get(key).and_then(number).filter(|n| (0.0..=65_535.0).contains(n) && *n > 0.0);
        let w = pixels("LR_size_maxWidth");
        let h = pixels("LR_size_maxHeight");
        let sizing = match self.text("LR_size_resizeType") {
            Some("longEdge") => h.or(w).map(|n| json!({"longEdge": n})),
            Some("shortEdge") => h.or(w).map(|n| json!({"shortEdge": n})),
            Some("wh") => (w.is_some() || h.is_some()).then(|| json!({"width": w, "height": h, "fit": "widthHeight"})),
            Some("dimensions") => w.zip(h).map(|(w, h)| json!({"width": w, "height": h, "fit": "dimensions"})),
            Some("megapixels") => positive("LR_size_megapixels").map(|n| json!({"megapixels": n})),
            _ => None,
        };
        if let Some(Value::Object(size)) = sizing {
            self.params.remove("longEdge");
            self.params.extend(size);
            self.copy("LR_size_doNotEnlarge", "dontEnlarge", "Prevent enlargement", |v| match v {
                Lua::Bool(b) => Some(json!(b)),
                _ => None,
            });
        } else {
            self.omitted.insert("Resize settings");
        }
    }

    fn metadata_settings(&mut self) {
        match self.text("LR_embeddedMetadataOption") {
            Some("all") => self.params.insert("metadata".into(), json!("all")),
            Some("allExceptCameraInfo") => self.params.insert("metadata".into(), json!("allExceptCamera")),
            Some("copyrightAndContactOnly") => {
                self.omitted.insert("Exact metadata selection");
                self.params.insert("metadata".into(), json!("copyright"))
            }
            None if self.get("LR_embeddedMetadataOption").is_none() && !self.flag("LR_minimizeEmbeddedMetadata") => None,
            _ => {
                // Our copyright mode can also carry a creator. For stricter or unknown
                // Adobe filters, omit metadata entirely until the user chooses otherwise.
                self.omitted.insert("Exact metadata selection");
                self.params.insert("metadata".into(), json!("none"))
            }
        };
        self.copy("LR_removeLocationMetadata", "removeLocation", "Remove location metadata", |v| match v {
            Lua::Bool(b) => Some(json!(b)),
            _ => None,
        });
        if self.flag("LR_removeFaceMetadata") || self.flag("LR_removePersonInfo") {
            self.omitted.insert("Exact people-metadata selection");
            self.params.insert("metadata".into(), json!("none"));
        }
        self.omit_if(self.text("LR_metadata_keywordOptions") == Some("lightroomHierarchical"), "Lightroom keyword hierarchy");
    }

    fn naming_settings(&mut self) {
        self.omit_if(self.text("LR_extensionCase") == Some("uppercase"), "Uppercase file extensions");
        if !self.flag("LR_renamingTokensOn") {
            return;
        }
        match self.text("LR_tokens").and_then(|s| naming(s, self.text("LR_tokenCustomString"))) {
            Some(name) => {
                self.params.insert("naming".into(), json!(name));
                self.copy("LR_initialSequenceNumber", "startNumber", "Starting sequence number", |v| integer(v, 0, 999_999).map(Value::from));
            }
            None => {
                self.omitted.insert("File naming template");
            }
        }
    }
}

// Lightroom writes the unprefixed setting names; SDK tables sometimes use the LR_ prefix.
fn setting<'a>(settings: &'a Lua, sdk_key: &str) -> Option<&'a Lua> {
    sdk_key.strip_prefix("LR_").and_then(|key| settings.get(key)).or_else(|| settings.get(sdk_key))
}

fn number(v: &Lua) -> Option<f64> {
    match v {
        Lua::Num(n) if n.is_finite() => Some(*n),
        _ => None,
    }
}

fn integer(v: &Lua, low: u32, high: u32) -> Option<u32> {
    let n = number(v)?;
    ((f64::from(low)..=f64::from(high)).contains(&n) && n.fract() == 0.0).then_some(n as u32)
}

fn naming(mut pattern: &str, custom: Option<&str>) -> Option<String> {
    if pattern.is_empty() || pattern.len() > 1024 {
        return None;
    }
    let mut out = String::new();
    while let Some((head, tail)) = pattern.split_once("{{") {
        if head.contains(['{', '}']) {
            return None;
        }
        out.push_str(head);
        let (token, rest) = tail.split_once("}}")?;
        let value = match token {
            "image_name" => "{name}",
            "image_folder" => "{folder}",
            "com.adobe.title" => "{title}",
            "custom_token" => custom.filter(|s| s.len() <= 1024 && !s.contains(['{', '}']))?,
            "naming_sequenceNumber_1Digit" => "{seq}",
            "naming_sequenceNumber_2Digits" => "{seq:2}",
            "naming_sequenceNumber_3Digits" => "{seq:3}",
            "naming_sequenceNumber_4Digits" => "{seq:4}",
            "naming_sequenceNumber_5Digits" => "{seq:5}",
            _ => return None,
        };
        out.push_str(value);
        pattern = rest;
    }
    if pattern.contains(['{', '}']) {
        return None;
    }
    out.push_str(pattern);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use crate::export::{Conflict, ExportOptions, MetadataPolicy, OutputSpace, ResizeMode, TiffCompression};

    // Original synthetic fixtures with fields from the public Lightroom Classic SDK's
    // built-in property keys. They contain no exported Adobe presets or personal paths.
    const JPEG: &str = r#"
        s = { type = "Export", title = "Event delivery", value = {
            LR_format = "JPEG",
            LR_jpeg_quality = 0.82,
            LR_jpeg_useLimitSize = true,
            LR_jpeg_limitSize = 2400,
            LR_export_colorSpace = "sRGB",
            LR_size_doConstrain = true,
            LR_size_resizeType = "longEdge",
            LR_size_maxWidth = 1200,
            LR_size_maxHeight = 3000,
            LR_size_units = "pixels",
            LR_size_doNotEnlarge = true,
            LR_useWatermark = true,
            LR_collisionHandling = "skip",
            LR_export_destinationType = "specificFolder",
            LR_export_destinationPathPrefix = "/other-mac/scratch",
            LR_renamingTokensOn = true,
            LR_tokens = "{{image_name}}_{{naming_sequenceNumber_3Digits}}",
            LR_initialSequenceNumber = 42,
            LR_removeLocationMetadata = true,
        } }
    "#;

    #[test]
    fn lightroom_export_preset_import_is_usable_and_keeps_other_presets() {
        let directory = crate::tests_xmp::temp_dir("lightroom-export-preset");
        let path = directory.join("delivery.lrtemplate");
        std::fs::write(&path, JPEG).unwrap();
        let mut session = Session::new();
        session.execute("export.savePreset", &json!({"name": "Event delivery", "params": {"format": "png"}})).unwrap();
        let input = json!({"path": path});
        let result = session.execute("export.importPreset", &input).unwrap();
        let named = result["name"].as_str().unwrap();
        assert_ne!(named, "Event delivery");
        assert_eq!(result["omitted"], json!(["Destination folder", "Existing-file policy", "Watermark"]));
        let p = session.export_params(&json!({"preset": named})).unwrap();
        assert!(p.get("dir").is_none() && p.get("path").is_none());
        let options = ExportOptions::from_params(&p).unwrap();
        assert_eq!((options.format, options.quality, options.limit_kb), (ExportFormat::Jpeg, 82, Some(2400)));
        let resize = options.resize.unwrap();
        assert_eq!((resize.mode, resize.value, resize.dont_enlarge), (ResizeMode::LongEdge, 3000.0, true));
        assert_eq!((options.naming.as_str(), options.start_number), ("{name}_{seq:3}", 42));
        assert_eq!(options.conflict, Conflict::Unique);
        assert!(options.remove_location);
        assert_eq!(session.export_params(&json!({"preset": "Event delivery"})).unwrap()["format"], "png");
        let again = session.execute("export.importPreset", &input).unwrap();
        assert_eq!(again["name"], named);
        assert_eq!(again["alreadyImported"], true);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lightroom_export_preset_tiff_keeps_dimensions_and_applies_privacy() {
        let template = br#"
            s = { type = "Export", value = {
                format = "TIFF", export_bitDepth = 16, export_colorSpace = "ProPhotoRGB",
                tiff_compressionMethod = "compressionMethod_LZW",
                size_doConstrain = true, size_resizeType = "wh",
                size_maxWidth = 8, size_maxHeight = 6, size_units = "cm",
                size_resolution = 100, size_resolutionUnits = "cm",
                embeddedMetadataOption = "copyrightAndContactOnly",
                removeFaceMetadata = true,
            } }
        "#;
        let (preset, omitted) = read(Path::new("for-print.lrtemplate"), template).unwrap();
        assert_eq!(preset.name, "for-print");
        let options = ExportOptions::from_params(&preset.params).unwrap();
        assert_eq!(options.bit_depth, Some(16));
        assert_eq!(options.color_space, OutputSpace::ProPhoto);
        assert_eq!(options.tiff_compression, TiffCompression::Lzw);
        assert_eq!(options.ppi, 254);
        let resize = options.resize.unwrap();
        assert_eq!((resize.mode, resize.value, resize.height), (ResizeMode::WidthHeight, 800.0, 600));
        assert_eq!(options.metadata, MetadataPolicy::None);
        assert_eq!(omitted, ["Exact metadata selection", "Exact people-metadata selection"]);
    }

    #[test]
    fn lightroom_export_preset_rejects_develop_presets_and_unsupported_formats() {
        let path = Path::new("wrong.lrtemplate");
        assert!(read(path, br#"s = { type = "Develop", value = { settings = {} } }"#).is_err());
        assert!(read(path, br#"s = { type = "Export", value = { LR_format = "PSB" } }"#).is_err());
    }
}
