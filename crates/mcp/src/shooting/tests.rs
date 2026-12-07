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
    assert_eq!(definitions["result"]["tools"].as_array().unwrap().len(), 9);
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
