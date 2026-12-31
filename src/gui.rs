//! A small window that finds Yomitan and runs the export.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::Duration;

use eframe::egui;
use rfd::MessageDialog;

use crate::discover;
use crate::export;
use crate::import;
use crate::util;

const DEFAULT_COLLECTION_NAME: &str = "yomitan-dictionaries-extracted.json";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    ExportZips,
    ExportJson,
    ImportJson,
}

fn format_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn db_label(path: &std::path::Path) -> String {
    let size = std::fs::metadata(path)
        .map(|m| format_size(m.len()))
        .unwrap_or_else(|_| "?".into());
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if let Some(storage_idx) = parts.iter().position(|&p| p == "storage") {
        let profile = if storage_idx >= 1 {
            parts[storage_idx - 1]
        } else {
            ""
        };
        let browser = if storage_idx >= 2 {
            parts[storage_idx - 2]
        } else {
            ""
        };
        let ctx = parts
            .iter()
            .find(|p| p.starts_with("moz-extension+++"))
            .and_then(|p| p.split_once("userContextId="))
            .map(|(_, id)| format!(" [container {id}]"))
            .unwrap_or_default();
        if !profile.is_empty() {
            return format!("{browser} / {profile}{ctx} ({size})");
        }
    }
    format!("{} ({size})", path.display())
}

enum Msg {
    Log(String),
    DbDone {
        paths: Vec<PathBuf>,
        error: Option<String>,
    },
    JobDone {
        ok: bool,
        message: String,
    },
}

enum Status {
    Searching,
    Found,
    NotFound,
}

struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    db_paths: Vec<PathBuf>,
    selected_db: usize,
    busy: bool,
    searching: bool,
    mode: Mode,
    output: String,
    log: String,
    status: Status,
    default_collection: String,
    default_zips: String,
    started: bool,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let output_home = discover::output_home();
        let default_collection = output_home
            .join(DEFAULT_COLLECTION_NAME)
            .display()
            .to_string();
        let default_zips = output_home.join("yomitan-zips").display().to_string();
        Self {
            tx,
            rx,
            db_paths: Vec::new(),
            selected_db: 0,
            busy: false,
            searching: false,
            mode: Mode::ExportZips,
            output: default_zips.clone(),
            log: String::new(),
            status: Status::Searching,
            default_collection,
            default_zips,
            started: false,
        }
    }

    fn current_db(&self) -> Option<&PathBuf> {
        self.db_paths.get(self.selected_db)
    }

    fn send_log(&self, text: &str) {
        let _ = self.tx.send(Msg::Log(text.to_string()));
    }

    fn start_search(&mut self, profile: Option<String>) {
        self.db_paths.clear();
        self.selected_db = 0;
        self.searching = true;
        self.status = Status::Searching;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let mut logger = |line: &str| {
                let _ = log_tx.send(Msg::Log(format!("{line}\n")));
            };
            match discover::find_all_databases(profile.as_deref(), &mut logger) {
                Ok(paths) => {
                    let _ = tx.send(Msg::DbDone { paths, error: None });
                }
                Err(error) => {
                    let _ = tx.send(Msg::DbDone {
                        paths: Vec::new(),
                        error: Some(error),
                    });
                }
            }
        });
    }

    fn choose_profile(&mut self) {
        if self.busy || self.searching {
            return;
        }
        let home = discover::output_home();
        let firefox = home.join(".mozilla").join("firefox");
        let initial = if firefox.is_dir() { firefox } else { home };
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose your Firefox or Zen profile folder")
            .set_directory(&initial)
            .pick_folder()
        {
            self.start_search(Some(folder.display().to_string()));
        }
    }

    fn browse(&mut self) {
        let current = util::expanduser(self.output.trim());
        let folder = current
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(discover::output_home);
        match self.mode {
            Mode::ExportZips => {
                if let Some(chosen) = rfd::FileDialog::new()
                    .set_title("Choose output folder")
                    .set_directory(&folder)
                    .pick_folder()
                {
                    self.output = chosen.display().to_string();
                }
            }
            Mode::ExportJson => {
                let file_name = current
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| DEFAULT_COLLECTION_NAME.to_string());
                if let Some(chosen) = rfd::FileDialog::new()
                    .set_title("Save collection file")
                    .set_directory(&folder)
                    .set_file_name(&file_name)
                    .add_filter("JSON file", &["json"])
                    .save_file()
                {
                    self.output = chosen.display().to_string();
                }
            }
            Mode::ImportJson => {
                if let Some(chosen) = rfd::FileDialog::new()
                    .set_title("Choose collection JSON to import")
                    .set_directory(&folder)
                    .add_filter("JSON file", &["json"])
                    .pick_file()
                {
                    self.output = chosen.display().to_string();
                }
            }
        }
    }

    fn start_export(&mut self) {
        if self.busy || self.searching {
            return;
        }
        let Some(db_path) = self.current_db().cloned() else {
            MessageDialog::new()
                .set_title("Yomitan not found")
                .set_description("Choose your Firefox or Zen profile folder first.")
                .set_level(rfd::MessageLevel::Warning)
                .show();
            return;
        };
        let raw_output = self.output.trim().to_string();
        if raw_output.is_empty() {
            MessageDialog::new()
                .set_title("No path")
                .set_description(if self.mode == Mode::ImportJson {
                    "Choose the collection JSON file to import."
                } else {
                    "Choose where to save the output."
                })
                .set_level(rfd::MessageLevel::Warning)
                .show();
            return;
        }
        let output = util::expanduser(&raw_output);
        let mode = self.mode;
        match mode {
            Mode::ExportZips if output.exists() && !output.is_dir() => {
                MessageDialog::new()
                    .set_title("Bad output")
                    .set_description(format!("This is not a folder:\n{}", output.display()))
                    .set_level(rfd::MessageLevel::Error)
                    .show();
                return;
            }
            Mode::ExportJson if output.is_dir() => {
                MessageDialog::new()
                    .set_title("Bad output")
                    .set_description(format!(
                        "This is a folder, not a file:\n{}",
                        output.display()
                    ))
                    .set_level(rfd::MessageLevel::Error)
                    .show();
                return;
            }
            Mode::ImportJson if !output.is_file() => {
                MessageDialog::new()
                    .set_title("File not found")
                    .set_description(format!("JSON file not found:\n{}", output.display()))
                    .set_level(rfd::MessageLevel::Error)
                    .show();
                return;
            }
            _ => {}
        }
        self.busy = true;
        self.send_log(if mode == Mode::ImportJson {
            "\nStarting import...\n"
        } else {
            "\nStarting export...\n"
        });
        let tx = self.tx.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let mut logger = |line: &str| {
                let _ = log_tx.send(Msg::Log(format!("{line}\n")));
            };
            let result = match mode {
                Mode::ExportZips => export::export_zips(&db_path, &output, &mut logger),
                Mode::ExportJson => {
                    if let Some(parent) = output.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    export::export_collection(&db_path, &output, &mut logger)
                }
                Mode::ImportJson => import::import_collection(&output, &db_path, &mut logger),
            };
            match result {
                Ok(()) => {
                    let _ = tx.send(Msg::JobDone {
                        ok: true,
                        message: if mode == Mode::ImportJson {
                            db_path.display().to_string()
                        } else {
                            output.display().to_string()
                        },
                    });
                }
                Err(err) => {
                    let _ = tx.send(Msg::JobDone {
                        ok: false,
                        message: err,
                    });
                }
            }
        });
    }

    fn handle_messages(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Msg::Log(text) => self.log.push_str(&text),
                Msg::DbDone { paths, error } => {
                    self.searching = false;
                    if !paths.is_empty() {
                        let count = paths.len();
                        self.log
                            .push_str(&format!("Found {count} Yomitan database(s):\n"));
                        for p in &paths {
                            self.log
                                .push_str(&format!("  {} — {}\n", db_label(p), p.display()));
                        }
                        self.db_paths = paths;
                        self.selected_db = 0;
                        self.status = Status::Found;
                    } else {
                        self.db_paths.clear();
                        self.selected_db = 0;
                        self.status = Status::NotFound;
                        if let Some(error) = error {
                            self.log.push_str(error.trim_end());
                            self.log.push('\n');
                        }
                    }
                }
                Msg::JobDone { ok, message } => {
                    self.busy = false;
                    let is_import = self.mode == Mode::ImportJson;
                    if ok {
                        self.log
                            .push_str(&format!("Finished: {message}\n"));
                        MessageDialog::new()
                            .set_title(if is_import {
                                "Import finished"
                            } else {
                                "Export finished"
                            })
                            .set_description(if is_import {
                                format!("Dictionary import finished.\n\n{message}")
                            } else {
                                format!("Dictionary export finished.\n\n{message}")
                            })
                            .set_level(rfd::MessageLevel::Info)
                            .show();
                    } else {
                        self.log.push_str(&format!("Error: {message}\n"));
                        MessageDialog::new()
                            .set_title(if is_import {
                                "Import failed"
                            } else {
                                "Export failed"
                            })
                            .set_description(message)
                            .set_level(rfd::MessageLevel::Error)
                            .show();
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.started {
            self.started = true;
            self.start_search(None);
        }
        self.handle_messages();
        ui.ctx().request_repaint_after(Duration::from_millis(100));

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            ui.label("Yomitan database:");
            match &self.status {
                Status::Searching => {
                    ui.label("Searching for Yomitan...");
                }
                Status::Found => {
                    let selected_label = self
                        .current_db()
                        .map(|p| db_label(p))
                        .unwrap_or_default();
                    if self.db_paths.len() > 1 {
                        ui.add_enabled_ui(!self.busy && !self.searching, |ui| {
                            egui::ComboBox::from_id_salt("yomitan_db_selector")
                                .width((ui.available_width() - 8.0).max(200.0))
                                .selected_text(selected_label)
                                .show_ui(ui, |ui| {
                                    for (i, p) in self.db_paths.iter().enumerate() {
                                        let label = db_label(p);
                                        ui.selectable_value(&mut self.selected_db, i, label)
                                            .on_hover_text(p.display().to_string());
                                    }
                                });
                        });
                    }
                    if let Some(p) = self.current_db() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("Selected: {}", p.display()))
                                    .color(egui::Color32::from_rgb(60, 160, 60)),
                            )
                            .wrap(),
                        );
                    }
                }
                Status::NotFound => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Not found automatically. Choose your Firefox or Zen profile folder, or click Search again.",
                            )
                            .color(egui::Color32::from_rgb(210, 140, 40)),
                        )
                        .wrap(),
                    );
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_search = !self.busy && !self.searching;
                if ui
                    .add_enabled(can_search, egui::Button::new("Search again"))
                    .clicked()
                {
                    self.start_search(None);
                }
                if ui
                    .add_enabled(
                        can_search,
                        egui::Button::new("Choose browser profile folder..."),
                    )
                    .clicked()
                {
                    self.choose_profile();
                }
            });

            ui.add_space(12.0);
            ui.label("Action:");
            let mode_before = self.mode;
            ui.radio_value(
                &mut self.mode,
                Mode::ExportZips,
                "Export: one ZIP per dictionary (restore one by one)",
            );
            ui.radio_value(
                &mut self.mode,
                Mode::ExportJson,
                "Export: one collection JSON file",
            );
            ui.radio_value(
                &mut self.mode,
                Mode::ImportJson,
                "Import: collection JSON into database (close browser first)",
            );
            if self.mode != mode_before
                && (self.output == self.default_collection || self.output == self.default_zips)
            {
                self.output = match self.mode {
                    Mode::ExportZips => self.default_zips.clone(),
                    Mode::ExportJson | Mode::ImportJson => self.default_collection.clone(),
                };
            }

            ui.add_space(10.0);
            ui.label(if self.mode == Mode::ImportJson {
                "Collection JSON to import:"
            } else {
                "Save to:"
            });
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 90.0).max(120.0);
                ui.add_enabled(
                    !self.busy,
                    egui::TextEdit::singleline(&mut self.output).desired_width(width),
                );
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Browse..."))
                    .clicked()
                {
                    self.browse();
                }
            });

            ui.add_space(12.0);
            let can_start = self.current_db().is_some() && !self.busy && !self.searching;
            let btn_label = if self.mode == Mode::ImportJson {
                "Start import"
            } else {
                "Start export"
            };
            if ui
                .add_enabled(
                    can_start,
                    egui::Button::new(btn_label).min_size(egui::vec2(ui.available_width(), 28.0)),
                )
                .clicked()
            {
                self.start_export();
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(if self.mode == Mode::ImportJson {
                    "Close Firefox or Zen Browser before importing. Uses little memory."
                } else {
                    "You can keep Firefox or Zen open. The tool uses little memory."
                })
                .weak(),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&self.log).monospace())
                            .wrap(),
                    );
                });
        });
    }
}

/// Open the window. Returns an error when no window can be opened.
pub fn run_gui() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([680.0, 540.0])
            .with_min_inner_size([560.0, 440.0])
            .with_title("Yomitan Dictionary Extractor"),
        ..Default::default()
    };
    eframe::run_native(
        "Yomitan Dictionary Extractor",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
    .map_err(|err| err.to_string())
}
