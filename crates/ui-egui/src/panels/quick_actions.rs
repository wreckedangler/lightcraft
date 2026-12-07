//! The everyday photo workflow, accessible in both the library and the editor.

use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::button::Button;
use crate::icons::Icon;
use crate::state::{RightPanel, ViewMode};
use crate::theme::Tokens;

fn in_grid(app: &LightcraftApp) -> bool {
    matches!(app.ui.view, ViewMode::PhotoGrid | ViewMode::SquareGrid)
}

pub(crate) fn show(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    if !in_grid(app) || app.ui.keyword_painter.is_some() {
        app.photo_selection_mode = false;
    }
    if app.ui.all_panels_hidden() {
        return;
    }

    let tokens = Tokens::get(ui.ctx());
    let blocked = app.ui.dialog.is_some()
        || super::notices::blocks_input(app)
        || super::library_problem::blocks_dialog_input(app)
        || crate::updates_ui::blocks_input(app);
    egui::Panel::top("quick_actions")
        .default_size(36.0)
        .resizable(false)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(12, 6)))
        .show(ui, |ui| {
            crate::widgets::announce_region(ui, egui::accesskit::Role::Toolbar, crate::i18n::tr("Photo Actions"));
            ui.add_enabled_ui(!blocked, |ui| ui.horizontal_wrapped(|ui| buttons(app, ui)));
        });
}

fn buttons(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let grid = in_grid(app);
    let has_photo = app.session.active().is_some();
    let deleted = app.session.source == lightcraft_engine::LibrarySource::RecentlyDeleted;

    command(app, ui, Button::new("Import Photos…").icon(Icon::Plus), "file.addPhotos");
    if !grid {
        command(app, ui, Button::new("Photo Grid").icon(Icon::GridPhoto), "view.photoGrid");
    }
    let edit_open = app.ui.view == ViewMode::Detail && app.ui.right == RightPanel::Edit && crate::docking::exposed(app, crate::docking::Panel::Tools);
    if !edit_open
        && Button::new("Edit").icon(Icon::Sliders).small().enabled(has_photo && !deleted).widget("quick:edit").show(ui).clicked()
        && run(app, ui, "view.detail", Value::Null)
        && (app.ui.right != RightPanel::Edit || !crate::docking::exposed(app, crate::docking::Panel::Tools))
    {
        run(app, ui, "panel.edit", Value::Null);
    }

    let undo = !app.session.undo.is_empty();
    let redo = !app.session.redo.is_empty();
    history(app, ui, "Undo", "edit.undo", undo);
    history(app, ui, "Redo", "edit.redo", redo);

    let selecting = app.photo_selection_mode;
    let visible = !app.session.visible().is_empty();
    let select = if selecting { Button::new("Done").primary() } else { Button::new("Select Photos").icon(Icon::Check) };
    if select.small().enabled(selecting || visible).widget("quick:selectPhotos").show(ui).clicked()
        && (app.ui.keyword_painter.is_none() || run(app, ui, "tool.keywordPainter", Value::Null))
        && (grid || run(app, ui, "view.photoGrid", Value::Null))
    {
        app.photo_selection_mode = !selecting;
    }
    if app.photo_selection_mode {
        command(app, ui, Button::new("Select All").enabled(visible), "library.selectAll");
        if Button::new("Deselect All").small().enabled(has_photo).widget("quick:clearSelection").show(ui).clicked() {
            run(app, ui, "library.select", json!({"ids": []}));
        }
    }

    if Button::new("New Album…").icon(Icon::Album).small().enabled(!deleted).widget("quick:newAlbum").show(ui).clicked() {
        run(app, ui, "dialog.newAlbum", json!({"openAfter": true}));
    }
    command(app, ui, Button::new("Export…").icon(Icon::Share).enabled(has_photo && !deleted && app.export.is_none()), "dialog.export");
}

fn history(app: &mut LightcraftApp, ui: &mut egui::Ui, label: &str, action: &str, enabled: bool) {
    let description = enabled.then(|| crate::menubar::live_label(app, action, label));
    let button = Button::new(label).enabled(enabled);
    let button = match description.as_deref() {
        Some(description) => button.tooltip(description),
        None => button,
    };
    command(app, ui, button, action);
}

fn command(app: &mut LightcraftApp, ui: &mut egui::Ui, button: Button<'_>, action: &str) {
    if button.small().widget(format!("quick:{action}")).show(ui).clicked() {
        run(app, ui, action, Value::Null);
    }
}

fn run(app: &mut LightcraftApp, ui: &egui::Ui, action: &str, params: Value) -> bool {
    match app.run(action, params) {
        Ok(_) => true,
        Err(error) => {
            app.toast_error(ui.ctx(), error);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::Headless;
    use std::time::Duration;

    const T: Duration = Duration::from_secs(20);

    fn demo(width: f32) -> Headless {
        let app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), crate::Services::default());
        let mut h = Headless::new(app, [width, 720.0], 1.0);
        h.step();
        h.step();
        h
    }

    fn click(h: &mut Headless, widget: &str) {
        let reply = h.request("ui.clickWidget", json!({"id": widget}), T);
        assert_eq!(reply["ok"], true, "{widget}: {reply}");
        h.step();
    }

    #[test]
    fn quick_actions_undo_redo_and_clear_the_entire_selection() {
        let mut h = demo(1200.0);
        let id = h.app.session.visible()[0];
        h.app.run("library.select", json!({"ids": [id.0]})).unwrap();
        let before = h.app.session.catalog.photo(id).unwrap().rating;
        let changed = if before == 5 { 1 } else { 5 };
        h.app.run("photo.rate", json!({"rating": changed})).unwrap();
        h.step();

        click(&mut h, "quick:edit.undo");
        assert_eq!(h.app.session.catalog.photo(id).unwrap().rating, before);
        click(&mut h, "quick:edit.redo");
        assert_eq!(h.app.session.catalog.photo(id).unwrap().rating, changed);

        h.app.run("view.detail", Value::Null).unwrap();
        h.step();
        click(&mut h, "quick:selectPhotos");
        assert!(h.app.photo_selection_mode && in_grid(&h.app));
        click(&mut h, "quick:library.selectAll");
        assert_eq!(h.app.session.selection.ids.len(), h.app.session.visible().len());
        click(&mut h, "quick:clearSelection");
        assert!(h.app.session.selection.ids.is_empty() && h.app.session.active().is_none());
        click(&mut h, "quick:selectPhotos");
        assert!(!h.app.photo_selection_mode);
    }

    #[test]
    fn quick_actions_stay_within_the_window_and_above_the_canvas() {
        for width in [420.0, 800.0, 1440.0] {
            let mut h = demo(width);
            click(&mut h, "quick:selectPhotos");
            let canvas = h.app.canvas_rect.unwrap();
            let wanted = ["quick:file.addPhotos", "quick:edit.undo", "quick:library.selectAll", "quick:newAlbum", "quick:dialog.export"];
            let mut rects = Vec::new();
            for id in wanted {
                let (_, r) = h.app.widgets.iter().find(|(widget, _)| widget == id).unwrap_or_else(|| panic!("missing {id} at {width}"));
                assert!(r.left() >= 0.0 && r.right() <= width && r.bottom() <= canvas.top(), "{id} at {width}: {r:?}, canvas {canvas:?}");
                assert!(rects.iter().all(|prior| !r.intersects(*prior)), "overlapping action {id} at {width}: {r:?}");
                rects.push(*r);
            }
        }
    }
}
