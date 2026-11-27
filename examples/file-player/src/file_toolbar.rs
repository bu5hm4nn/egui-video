use eframe::egui;

pub(super) enum Action {
    None,
    Load,
    Clear,
}

pub(super) fn show(ui: &mut egui::Ui, path: &mut String, can_clear: bool) -> Action {
    let (load, clear) = ui
        .horizontal(|ui| {
            if ui.button("Browse…").clicked() {
                if let Some(file) = rfd::FileDialog::new()
                    .add_filter("Videos", &["mp4", "mkv", "gif", "webm", "mov"])
                    .pick_file()
                {
                    *path = file.to_string_lossy().into_owned();
                }
            }
            let load = ui
                .add_enabled(!path.trim().is_empty(), egui::Button::new("Load"))
                .clicked();
            let clear = ui
                .add_enabled(can_clear, egui::Button::new("Clear"))
                .clicked();
            (load, clear)
        })
        .inner;
    let field = ui.add(
        egui::TextEdit::singleline(path)
            .hint_text("Video path")
            .desired_width(ui.available_width()),
    );
    if clear {
        Action::Clear
    } else if load || (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
        Action::Load
    } else {
        Action::None
    }
}
