#![allow(clippy::unwrap_used)]

use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::Server;

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("lightcraft-shoot-workflow-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rpc(server: &mut Server, method: &str, params: Value) -> Value {
    server.handle(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})).unwrap()
}

fn call(server: &mut Server, name: &str, arguments: Value) -> Value {
    let result = rpc(server, "tools/call", json!({"name":name,"arguments":arguments}));
    assert!(result.get("error").is_none() && result["result"]["isError"] != true, "{result}");
    result["result"]["structuredContent"].clone()
}

#[test]
fn shooting_workflow_reports_every_photo_and_preserves_existing_files() {
    let folder = Folder::new();
    let input = folder.0.join("Input");
    let output = input.join("Output");
    fs::create_dir_all(input.join("A")).unwrap();
    fs::create_dir_all(input.join("B")).unwrap();
    fs::create_dir_all(output.join("Export")).unwrap();
    fs::write(output.join("Export/DSCF1000.jpg"), b"existing client copy").unwrap();
    for (dir, green) in [("A", 64), ("B", 144)] {
        let img = Rgba8::from_fn(96, 80, |x, y| [((x * 11 + y * 7) % 222) as u8, green, 160, 255]);
        fs::write(input.join(dir).join("DSCF1000.png"), encode_image("png", &img, 95).unwrap()).unwrap();
    }
    fs::write(input.join("Broken.png"), b"incomplete file").unwrap();
    fs::write(
        input.join("Portrait.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
        <rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
        crs:PresetType="Normal" crs:Name="Portrait Test" crs:Exposure2012="0.35" crs:Contrast2012="12"/>
        </rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();

    let mut server = Server::new(Box::new(Shooting::open(&input, &output, Path::new(".catalog")).unwrap()));
    let definitions = rpc(&mut server, "tools/list", json!({}));
    let tools = rows(&definitions["result"], "tools");
    for name in ["shoot_import", "shoot_style", "shoot_select", "shoot_export"] {
        assert!(tools.iter().any(|tool| tool["name"] == name), "missing tool {name}");
    }
    assert_eq!(rpc(&mut server, "resources/list", json!({}))["result"]["resources"], json!([]));
    assert_eq!(rpc(&mut server, "tools/call", json!({"name":"run_command","arguments":{"command":"edit.undo"}}))["result"]["isError"], true);
    assert_eq!(rpc(&mut server, "tools/call", json!({"name":"shoot_import","arguments":{"paths":["../"]}}))["result"]["isError"], true);
    let imported = call(&mut server, "shoot_import", json!({}));
    assert_eq!(imported["total"], 3);
    assert_eq!(imported["available"], 2);
    assert_eq!(imported["counts"]["failed"], 1);
    let imported = call(&mut server, "shoot_import", json!({}));
    assert_eq!(imported["counts"]["existing"], 2);
    let imported_rows = call(&mut server, "shoot_report", json!({"stage":"import","status":"existing"}));
    let ids: Vec<_> = rows(&imported_rows, "photos").iter().map(|row| row["id"].as_u64().unwrap()).collect();
    assert_eq!(call(&mut server, "shoot_assess", json!({}))["assessed"], 2);
    let preview = rpc(&mut server, "tools/call", json!({"name":"shoot_preview","arguments":{"ids":ids}}));
    assert_eq!(preview["result"]["structuredContent"]["rendered"], 2);
    assert_eq!(preview["result"]["content"][1]["type"], "image");

    let uploaded = call(&mut server, "shoot_import_preset", json!({"path":"Portrait.xmp"}));
    assert_eq!(uploaded["imported"][0]["name"], "Portrait Test");
    let preset = uploaded["imported"][0]["id"].as_str().unwrap();
    assert!(rows(&call(&mut server, "shoot_presets", json!({})), "presets").iter().any(|row| row["id"] == preset));
    let crop = json!({"id":ids[0],"rect":[0.125,0.125,0.875,0.875]});
    let developed = call(&mut server, "shoot_develop", json!({"ids":ids,"preset":"Portrait Test","crops":[crop]}));
    assert_eq!(developed["preset"]["id"], preset);
    assert_eq!(developed["readyToExport"], 2);
    let exported = call(&mut server, "shoot_export", json!({"ids":[ids[0],999_999,ids[1]]}));
    assert_eq!(exported["selected"], 3);
    assert_eq!(exported["written"], 2, "{exported}");
    assert_eq!(exported["missing"], 1);
    let manifest: Value = serde_json::from_slice(&fs::read(exported["reportPath"].as_str().unwrap()).unwrap()).unwrap();
    let delivered = rows(&manifest, "photos");
    assert_eq!(delivered[0]["width"], 72);
    assert_eq!(delivered[1]["status"], "failed");
    assert_eq!(delivered[2]["status"], "written");
    assert_ne!(delivered[0]["path"], delivered[2]["path"]);
    for row in [0, 2] {
        let path = delivered[row]["path"].as_str().unwrap();
        assert!(fs::read(path).unwrap().starts_with(&[0xff, 0xd8]));
    }
    assert_eq!(fs::read(output.join("Export/DSCF1000.jpg")).unwrap(), b"existing client copy");
    assert_eq!(call(&mut server, "shoot_undo_develop", json!({}))["undone"], "Shooting Adjustments");

    drop(server);
    let mut shoot = Shooting::open(&input, &output, Path::new(".catalog")).unwrap();
    shoot.set_progress(Some(Box::new(|done, _, _| done < 1)));
    let result = shoot.shoot("shoot_export", &json!({"ids":ids,"dir":"Cancelled"}));
    assert!(!result.is_error, "{result:?}");
    let cancelled = result.structured.unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["written"], 1);
    assert_eq!(cancelled["counts"]["unattempted"], 1);
    let details = shoot.page(&json!({"stage":"export","status":"unattempted"})).unwrap();
    assert_eq!(details["photos"][0]["id"], ids[1]);
}

#[test]
fn shooting_style_guides_curation_and_applies_only_to_the_selected_photos() {
    let folder = Folder::new();
    let input = folder.0.join("Input");
    let output = folder.0.join("Output");
    let library = Path::new(".catalog");
    fs::create_dir(&input).unwrap();
    fs::create_dir(&output).unwrap();
    for (name, green) in [("A.png", 64), ("B.png", 144)] {
        let image = Rgba8::from_fn(96, 80, |x, y| [((x * 11 + y * 7) % 222) as u8, green, 160, 255]);
        fs::write(input.join(name), encode_image("png", &image, 95).unwrap()).unwrap();
    }

    let mut server = Server::new(Box::new(Shooting::open(&input, &output, library).unwrap()));
    assert!(call(&mut server, "shoot_style", json!({}))["style"].is_null());
    let brief = json!({
        "name":"Ruhiges Editorial",
        "selection":"Ein enger Einstieg und eine Pause zwischen ähnlichen Motiven.",
        "editing":"Luftige Mitteltöne, aber natürliche Farben.",
        "crop":"Blickrichtung frei lassen und Hände im Bild halten.",
        "adjustments":[{"id":"light.exposure","value":0.75}]
    });
    let style = call(&mut server, "shoot_style", json!({"brief":brief,"includeControls":true}));
    assert_eq!(style["style"], brief);
    assert!(!style["controls"].is_null(), "{style}");
    assert_eq!(call(&mut server, "shoot_style", json!({}))["style"], brief);

    assert_eq!(call(&mut server, "shoot_import", json!({}))["available"], 2);
    assert_eq!(call(&mut server, "shoot_assess", json!({}))["assessed"], 2);
    let imported = call(&mut server, "shoot_report", json!({"stage":"import"}));
    let photos = rows(&imported, "photos");
    let selected = photos[0]["id"].as_u64().unwrap();
    let omitted = photos[1]["id"].as_u64().unwrap();

    let rationale = "Das erste Bild eröffnet die Strecke mit Raum in Blickrichtung.";
    let omission = "Die Wiederholung trägt nichts zur Strecke bei.";
    let curation = call(
        &mut server,
        "shoot_select",
        json!({"ids":[selected],"rationale":rationale,"decisions":[{"id":selected,"reason":rationale},{"id":omitted,"reason":omission}]}),
    );
    assert_eq!(curation["stage"], "select");
    assert_eq!(curation["selected"], 1);
    assert_eq!(curation["omitted"], 1);
    for (status, id, reason) in [("selected", selected, rationale), ("omitted", omitted, omission)] {
        let report = call(&mut server, "shoot_report", json!({"stage":"select","status":status}));
        let found = rows(&report, "photos");
        assert_eq!(found.len(), 1, "{report}");
        assert_eq!(found[0]["status"], status);
        assert_eq!(found[0]["id"], id);
        assert_eq!(found[0]["reason"], reason);
    }

    let developed = call(
        &mut server,
        "shoot_develop",
        json!({"selection":"curated","autoTone":false,"autoWhiteBalance":false,"lensCorrections":false,"autoCrop":false}),
    );
    assert_eq!(developed["readyToExport"], 1);
    assert_eq!(developed["counts"]["changed"], 1);
    assert_eq!(developed["style"]["name"], brief["name"]);
    let changes = call(&mut server, "shoot_report", json!({"stage":"develop"}));
    let photos = rows(&changes, "photos");
    assert_eq!(photos.len(), 1);
    assert_eq!(photos[0]["id"], selected);
    assert!(rows(&photos[0], "changes").contains(&json!("style")), "{changes}");

    let exported = call(&mut server, "shoot_export", json!({"selection":"developed"}));
    assert_eq!(exported["written"], 1, "{exported}");
    let manifest: Value = serde_json::from_slice(&fs::read(exported["reportPath"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(manifest["style"], brief);
    assert_eq!(manifest["rationale"], rationale);

    let mut tuned = brief.clone();
    tuned["adjustments"][0]["value"] = json!(0.5);
    call(&mut server, "shoot_style", json!({"brief":tuned}));
    let selection = call(&mut server, "shoot_report", json!({"stage":"select","status":"selected"}));
    assert_eq!(selection["photos"][0]["id"], selected);
    assert_eq!(selection["style"], tuned);
    let stale = rpc(&mut server, "tools/call", json!({"name":"shoot_export","arguments":{"selection":"developed"}}));
    assert_eq!(stale["result"]["isError"], true, "{stale}");

    let replacement = json!({"name":"Kontrastreiche Reportage","selection":"Nähe und Bewegung.","editing":"Kräftige Schatten."});
    assert_eq!(call(&mut server, "shoot_style", json!({"brief":replacement}))["style"]["name"], replacement["name"]);
    for (name, arguments) in [
        ("shoot_report", json!({"stage":"select"})),
        ("shoot_develop", json!({"selection":"curated"})),
        ("shoot_export", json!({"selection":"developed"})),
    ] {
        let rejected = rpc(&mut server, "tools/call", json!({"name":name,"arguments":arguments}));
        assert_eq!(rejected["result"]["isError"], true, "retained a selection from the previous brief: {rejected}");
    }
    assert!(call(&mut server, "shoot_style", json!({"clear":true}))["style"].is_null());

    drop(server);
    let reopened = Shooting::open(&input, &output, library).unwrap();
    assert_eq!(reopened.session.develop_of(PhotoId(selected)).unwrap().light.exposure, 0.75);
    assert_eq!(reopened.session.develop_of(PhotoId(omitted)).unwrap().light.exposure, 0.0);
}
