//! The everyday photo workflow, accessible in both the library and the editor.

use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::button::Button;
use crate::docking::{self, Panel};
use crate::icons::Icon;
use crate::sidebar::SidebarSection;
use crate::state::{RightPanel, ViewMode};
use crate::theme::Tokens;
use lightcraft_engine::LibrarySource;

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
        .default_size(42.0)
        .resizable(false)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(12, 6)))
        .show(ui, |ui| {
            crate::widgets::announce_region(ui, egui::accesskit::Role::Toolbar, crate::i18n::tr("Photo Actions"));
            ui.add_enabled_ui(!blocked, |ui| ui.horizontal_wrapped(|ui| buttons(app, ui)));
        });
}

fn buttons(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let has_photo = app.session.active().is_some();
    let deleted = app.session.source == LibrarySource::RecentlyDeleted;
    let viewing_photos = in_grid(app);
    let editing = app.ui.view == ViewMode::Detail && app.ui.right == RightPanel::Edit && docking::exposed(app, Panel::Tools);

    if workspace_button(ui, Button::new("Photos").icon(Icon::Photos), "quick:view.photoGrid", viewing_photos) {
        open_photos(app, ui);
    }
    if workspace_button(ui, Button::new("Edit").icon(Icon::Sliders).enabled(has_photo && !deleted), "quick:edit", editing)
        && !editing
        && run(app, ui, "view.detail", Value::Null)
        && (app.ui.right != RightPanel::Edit || !docking::exposed(app, Panel::Tools))
    {
        run(app, ui, "panel.edit", Value::Null);
    }
    if Button::new("Albums").icon(Icon::Album).widget("quick:albums").show(ui).clicked()
        && open_photos(app, ui)
        && run(app, ui, "ui.dock", json!({"operation": "open", "panel": "library"}))
    {
        app.ui.sidebar.reveal(SidebarSection::Albums);
        super::left::focus_section(ui.ctx(), SidebarSection::Albums);
    }
    if app.session.source != LibrarySource::All
        && Button::new("All Photos").icon(Icon::GridPhoto).widget("quick:allPhotos").show(ui).clicked()
        && run(app, ui, "library.source", json!({"kind": "all"}))
    {
        open_photos(app, ui);
    }

    command(app, ui, Button::new("Import Photos…").icon(Icon::Plus), "file.addPhotos");

    let undo = !app.session.undo.is_empty();
    let redo = !app.session.redo.is_empty();
    history(app, ui, "Undo", "edit.undo", undo);
    history(app, ui, "Redo", "edit.redo", redo);

    let selecting = app.photo_selection_mode;
    let visible = !app.session.visible().is_empty();
    let select = if selecting { Button::new("Done").primary() } else { Button::new("Select Photos").icon(Icon::Check) };
    if select.enabled(selecting || visible).widget("quick:selectPhotos").show(ui).clicked()
        && (app.ui.keyword_painter.is_none() || run(app, ui, "tool.keywordPainter", Value::Null))
        && (selecting || open_photos(app, ui))
    {
        app.photo_selection_mode = !selecting;
    }
    if app.photo_selection_mode {
        command(app, ui, Button::new("Select All").enabled(visible), "library.selectAll");
        if Button::new("Deselect All").enabled(has_photo).widget("quick:clearSelection").show(ui).clicked() {
            run(app, ui, "library.select", json!({"ids": []}));
        }
    }

    if Button::new("New Album…").icon(Icon::Album).enabled(!deleted).widget("quick:newAlbum").show(ui).clicked() {
        run(app, ui, "dialog.newAlbum", json!({"openAfter": true}));
    }
    command(app, ui, Button::new("Export…").icon(Icon::Share).enabled(has_photo && !deleted && app.export.is_none()), "dialog.export");
    if app.last_photo_export_report.is_some() {
        command(app, ui, Button::new("Last Export Report…"), "dialog.exportReport");
    }
}

fn workspace_button(ui: &mut egui::Ui, button: Button<'_>, id: &str, current: bool) -> bool {
    let button = if current { button.icon(Icon::Check).primary() } else { button };
    let response = button.widget(id).show(ui);
    let state = if current { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False };
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_toggled(state));
    response.clicked()
}

fn open_photos(app: &mut LightcraftApp, ui: &egui::Ui) -> bool {
    (in_grid(app) || run(app, ui, "view.photoGrid", Value::Null))
        && (app.ui.right != RightPanel::Edit
            || !docking::exposed(app, Panel::Tools)
            || run(app, ui, "ui.dock", json!({"operation": "close", "panel": "tools"})))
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
    if button.widget(format!("quick:{action}")).show(ui).clicked() {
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
    fn quick_actions_return_to_photos_reveal_albums_and_find_all_photos() {
        let mut h = demo(1200.0);
        let id = h.app.session.visible()[0];
        h.app.run("library.select", json!({"ids": [id.0]})).unwrap();
        let made = h.app.run("album.create", json!({"name": "A trip", "addSelected": true})).unwrap();
        let album = made["id"].as_u64().unwrap();
        h.app.run("library.source", json!({"kind": "album", "id": album})).unwrap();
        let source = h.app.session.source;
        h.step();

        click(&mut h, "quick:edit");
        assert_eq!(h.app.ui.view, ViewMode::Detail);
        assert_eq!(h.app.ui.right, RightPanel::Edit);
        assert!(docking::exposed(&h.app, Panel::Tools));
        click(&mut h, "quick:view.photoGrid");
        assert!(in_grid(&h.app));
        assert_eq!(h.app.session.source, source);
        assert!(!docking::exposed(&h.app, Panel::Tools));

        h.app.ui.sidebar.set_hidden(SidebarSection::Albums, true);
        if h.app.ui.left_panel {
            h.app.run("ui.dock", json!({"operation": "close", "panel": "library"})).unwrap();
        }
        h.step();
        click(&mut h, "quick:albums");
        assert!(docking::exposed(&h.app, Panel::Library));
        assert!(h.app.ui.sidebar.shown().any(|s| s == SidebarSection::Albums));
        assert!(h.app.widgets.iter().any(|(id, _)| id == &format!("source:album:{album}")));
        let key = h.request("ui.key", json!({"key": "Enter"}), T);
        assert_eq!(key["ok"], true, "{key}");
        h.step();
        assert!(h.app.ui.sidebar.is_collapsed(SidebarSection::Albums), "focus went to the Albums section");

        click(&mut h, "quick:allPhotos");
        assert_eq!(h.app.session.source, LibrarySource::All);
        assert!(in_grid(&h.app));
        assert!(h.app.session.visible().len() > 1);
    }

    #[test]
    fn quick_actions_grid_offers_a_way_out_of_an_empty_search() {
        let mut h = demo(900.0);
        h.app.run("view.photoGrid", Value::Null).unwrap();
        let photos = h.app.session.visible().len();
        h.app.run("library.filter", json!({"text": "no-lightcraft-demo-photo-has-this-name"})).unwrap();
        h.step();
        assert!(h.app.session.visible().is_empty());

        click(&mut h, "button:emptyClearFilters");
        assert_eq!(h.app.session.visible().len(), photos);
        assert!(h.app.ui.search.is_empty());
    }

    #[test]
    fn quick_actions_stay_within_the_window_and_above_the_canvas() {
        for width in [420.0, 800.0, 1440.0] {
            let mut h = demo(width);
            click(&mut h, "quick:selectPhotos");
            let canvas = h.app.canvas_rect.unwrap();
            let wanted = [
                "quick:view.photoGrid",
                "quick:edit",
                "quick:albums",
                "quick:file.addPhotos",
                "quick:edit.undo",
                "quick:library.selectAll",
                "quick:newAlbum",
                "quick:dialog.export",
            ];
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
