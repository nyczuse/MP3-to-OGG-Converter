#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod converter;

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui;

use crate::converter::{
    BatchProgress, BatchSummary, ConversionStats, convert_folder_mp3_to_ogg, convert_mp3_to_ogg,
    default_output_dir, default_output_path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConversionMode {
    SingleFile,
    Folder,
}

enum BatchEvent {
    Progress(BatchProgress),
    Finished(Result<BatchSummary, String>),
}

enum ConversionState {
    Idle,
    RunningFile {
        rx: Receiver<Result<ConversionStats, String>>,
        output_path: PathBuf,
    },
    RunningFolder {
        rx: Receiver<BatchEvent>,
        output_dir: PathBuf,
        progress: Option<BatchProgress>,
    },
    DoneFile {
        stats: ConversionStats,
        output_path: PathBuf,
    },
    DoneFolder {
        summary: BatchSummary,
        output_dir: PathBuf,
    },
    Error(String),
}

struct Mp3ToOggApp {
    mode: ConversionMode,
    input_path: Option<PathBuf>,
    output_path: Option<PathBuf>,
    input_dir: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    include_subfolders: bool,
    quality: f32,
    state: ConversionState,
}

impl Default for Mp3ToOggApp {
    fn default() -> Self {
        Self {
            mode: ConversionMode::SingleFile,
            input_path: None,
            output_path: None,
            input_dir: None,
            output_dir: None,
            include_subfolders: true,
            quality: 0.5,
            state: ConversionState::Idle,
        }
    }
}

impl Mp3ToOggApp {
    fn is_running(&self) -> bool {
        matches!(
            self.state,
            ConversionState::RunningFile { .. } | ConversionState::RunningFolder { .. }
        )
    }

    fn set_input_file(&mut self, path: PathBuf) {
        self.mode = ConversionMode::SingleFile;
        self.output_path = Some(default_output_path(&path));
        self.input_path = Some(path);
        if !self.is_running() {
            self.state = ConversionState::Idle;
        }
    }

    fn set_input_folder(&mut self, path: PathBuf) {
        self.mode = ConversionMode::Folder;
        self.output_dir = Some(default_output_dir(&path));
        self.input_dir = Some(path);
        if !self.is_running() {
            self.state = ConversionState::Idle;
        }
    }

    fn quality_label(quality: f32) -> &'static str {
        if quality < 0.0 {
            "Very low (small file)"
        } else if quality < 0.3 {
            "Low"
        } else if quality < 0.55 {
            "Medium / Good"
        } else if quality < 0.8 {
            "High"
        } else {
            "Highest"
        }
    }

    fn start_file_conversion(&mut self, ctx: &egui::Context) {
        let Some(input) = self.input_path.clone() else {
            return;
        };
        let output = self
            .output_path
            .clone()
            .unwrap_or_else(|| default_output_path(&input));
        let quality = self.quality;

        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        let output_for_thread = output.clone();

        thread::spawn(move || {
            let result = convert_mp3_to_ogg(&input, &output_for_thread, quality)
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(result);
            ctx_clone.request_repaint();
        });

        self.state = ConversionState::RunningFile {
            rx,
            output_path: output,
        };
    }

    fn start_folder_conversion(&mut self, ctx: &egui::Context) {
        let Some(input_dir) = self.input_dir.clone() else {
            return;
        };
        let output_dir = self
            .output_dir
            .clone()
            .unwrap_or_else(|| default_output_dir(&input_dir));
        let quality = self.quality;
        let recursive = self.include_subfolders;

        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        let output_for_thread = output_dir.clone();

        thread::spawn(move || {
            let tx_progress = tx.clone();
            let ctx_progress = ctx_clone.clone();
            let mut last_update = std::time::Instant::now();
            let result = convert_folder_mp3_to_ogg(
                &input_dir,
                &output_for_thread,
                quality,
                recursive,
                move |progress| {
                    if progress.completed != progress.total
                        && last_update.elapsed() < std::time::Duration::from_millis(100)
                    {
                        return;
                    }
                    last_update = std::time::Instant::now();
                    let _ = tx_progress.send(BatchEvent::Progress(progress));
                    ctx_progress.request_repaint();
                },
            )
            .map_err(|err| format!("{err:#}"));

            let _ = tx.send(BatchEvent::Finished(result));
            ctx_clone.request_repaint();
        });

        self.state = ConversionState::RunningFolder {
            rx,
            output_dir,
            progress: None,
        };
    }

    fn poll_conversion(&mut self) {
        let next_state = match &mut self.state {
            ConversionState::RunningFile { rx, output_path } => match rx.try_recv() {
                Ok(Ok(stats)) => Some(ConversionState::DoneFile {
                    stats,
                    output_path: output_path.clone(),
                }),
                Ok(Err(err)) => Some(ConversionState::Error(err)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(ConversionState::Error("The conversion thread stopped unexpectedly.".into()))
                }
            },
            ConversionState::RunningFolder {
                rx,
                output_dir,
                progress,
            } => {
                let mut final_state = None;
                loop {
                    match rx.try_recv() {
                        Ok(BatchEvent::Progress(p)) => {
                            *progress = Some(p);
                        }
                        Ok(BatchEvent::Finished(Ok(summary))) => {
                            final_state = Some(ConversionState::DoneFolder {
                                summary,
                                output_dir: output_dir.clone(),
                            });
                            break;
                        }
                        Ok(BatchEvent::Finished(Err(err))) => {
                            final_state = Some(ConversionState::Error(err));
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            final_state = Some(ConversionState::Error(
                                "The folder conversion thread stopped unexpectedly.".into(),
                            ));
                            break;
                        }
                    }
                }
                final_state
            }
            _ => None,
        };

        if let Some(new_state) = next_state {
            self.state = new_state;
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.is_running() {
            return;
        }
        let dropped_path = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .find_map(|file| file.path.clone())
        });
        if let Some(path) = dropped_path {
            if path.is_dir() {
                self.set_input_folder(path);
            } else {
                self.set_input_file(path);
            }
        }
    }

    fn render_status_card(
        ui: &mut egui::Ui,
        accent: egui::Color32,
        title: &str,
        add_contents: impl FnOnce(&mut egui::Ui),
    ) {
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                25,
            ))
            .stroke(egui::Stroke::new(1.0_f32, accent))
            .corner_radius(10.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(title).strong().color(accent));
                ui.add_space(4.0);
                add_contents(ui);
            });
    }

    fn render_single_file_cards(
        &mut self,
        ui: &mut egui::Ui,
        is_running: bool,
        drop_stroke: egui::Stroke,
    ) {
        egui::Frame::group(ui.style())
            .stroke(drop_stroke)
            .corner_radius(10.0)
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("1. Input file (MP3)").strong());
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let button =
                        egui::Button::new("Choose MP3...").min_size(egui::vec2(135.0, 32.0));
                    if ui.add_enabled(!is_running, button).clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("MP3 files", &["mp3"])
                            .pick_file()
                        {
                            self.set_input_file(path);
                        }
                    }

                    ui.add_space(8.0);
                    match &self.input_path {
                        Some(path) => {
                            ui.label(egui::RichText::new(path.display().to_string()).monospace());
                        }
                        None => {
                            ui.label(
                                egui::RichText::new("No file selected")
                                    .italics()
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    }
                });
            });

        ui.add_space(12.0);

        egui::Frame::group(ui.style())
            .corner_radius(10.0)
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("2. Output file (OGG)").strong());
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let button =
                        egui::Button::new("Change save location...").min_size(egui::vec2(135.0, 32.0));
                    if ui
                        .add_enabled(!is_running && self.input_path.is_some(), button)
                        .clicked()
                    {
                        let mut dialog =
                            rfd::FileDialog::new().add_filter("OGG Vorbis files", &["ogg"]);
                        if let Some(out) = &self.output_path {
                            if let Some(name) = out.file_name().and_then(|n| n.to_str()) {
                                dialog = dialog.set_file_name(name);
                            }
                            if let Some(parent) = out.parent() {
                                dialog = dialog.set_directory(parent);
                            }
                        }
                        if let Some(path) = dialog.save_file() {
                            self.output_path = Some(path);
                        }
                    }

                    ui.add_space(8.0);
                    match &self.output_path {
                        Some(path) => {
                            ui.label(egui::RichText::new(path.display().to_string()).monospace());
                        }
                        None => {
                            ui.label(
                                egui::RichText::new("Set automatically after selecting an MP3")
                                    .italics()
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    }
                });
            });
    }

    fn render_folder_cards(
        &mut self,
        ui: &mut egui::Ui,
        is_running: bool,
        drop_stroke: egui::Stroke,
    ) {
        egui::Frame::group(ui.style())
            .stroke(drop_stroke)
            .corner_radius(10.0)
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("1. Input folder (MP3 files)").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled(
                            !is_running,
                            egui::Checkbox::new(
                                &mut self.include_subfolders,
                                "Preserve subfolder structure",
                            ),
                        );
                    });
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let button =
                        egui::Button::new("Choose folder...").min_size(egui::vec2(135.0, 32.0));
                    if ui.add_enabled(!is_running, button).clicked() {
                        if let Some(path) = rfd::FileDialog::new().pick_folder() {
                            self.set_input_folder(path);
                        }
                    }

                    ui.add_space(8.0);
                    match &self.input_dir {
                        Some(path) => {
                            ui.label(egui::RichText::new(path.display().to_string()).monospace());
                        }
                        None => {
                            ui.label(
                                egui::RichText::new("No folder selected")
                                    .italics()
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    }
                });
            });

        ui.add_space(12.0);

        egui::Frame::group(ui.style())
            .corner_radius(10.0)
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("2. Output folder (OGG files)").strong());
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let button =
                        egui::Button::new("Choose folder...").min_size(egui::vec2(135.0, 32.0));
                    if ui.add_enabled(!is_running, button).clicked() {
                        let mut dialog = rfd::FileDialog::new();
                        if let Some(dir) = self.output_dir.as_ref().or(self.input_dir.as_ref()) {
                            if dir.exists() {
                                dialog = dialog.set_directory(dir);
                            } else if let Some(parent) = dir.parent() {
                                dialog = dialog.set_directory(parent);
                            }
                        }
                        if let Some(path) = dialog.pick_folder() {
                            self.output_dir = Some(path);
                        }
                    }

                    ui.add_space(8.0);
                    match &self.output_dir {
                        Some(path) => {
                            ui.label(egui::RichText::new(path.display().to_string()).monospace());
                        }
                        None => {
                            ui.label(
                                egui::RichText::new("Set automatically after selecting a folder")
                                    .italics()
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    }
                });
            });
    }
}

impl eframe::App for Mp3ToOggApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_conversion();
        self.handle_dropped_files(ctx);

        let is_running = self.is_running();
        let is_hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(24.0))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    let heading_resp = ui
                        .add_enabled(
                            !is_running,
                            egui::Button::new(
                                egui::RichText::new("MP3 to OGG Converter")
                                    .size(24.0)
                                    .strong(),
                            )
                            .frame(false),
                        )
                        .on_hover_text("Click to switch between single file and entire folder");
                    if heading_resp.clicked() {
                        self.mode = match self.mode {
                            ConversionMode::SingleFile => ConversionMode::Folder,
                            ConversionMode::Folder => ConversionMode::SingleFile,
                        };
                        self.state = ConversionState::Idle;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Drag an MP3 file or folder into the window, or select it manually",
                        )
                        .color(egui::Color32::GRAY),
                    );
                    ui.add_space(10.0);

                    ui.horizontal(|ui| {
                        let available = ui.available_width();
                        let pair_width = 290.0;
                        ui.add_space(((available - pair_width) / 2.0).max(0.0));

                        ui.add_enabled_ui(!is_running, |ui| {
                            if ui
                                .selectable_label(
                                    self.mode == ConversionMode::SingleFile,
                                    egui::RichText::new("  Single file  ").size(14.0),
                                )
                                .clicked()
                            {
                                self.mode = ConversionMode::SingleFile;
                                self.state = ConversionState::Idle;
                            }
                            if ui
                                .selectable_label(
                                    self.mode == ConversionMode::Folder,
                                    egui::RichText::new("  Entire folder  ").size(14.0),
                                )
                                .clicked()
                            {
                                self.mode = ConversionMode::Folder;
                                self.state = ConversionState::Idle;
                            }
                        });
                    });
                });

                ui.add_space(14.0);

                let drop_stroke = if is_hovering_file {
                    egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(99, 102, 241))
                } else {
                    egui::Stroke::new(1.0_f32, egui::Color32::from_gray(70))
                };

                match self.mode {
                    ConversionMode::SingleFile => {
                        self.render_single_file_cards(ui, is_running, drop_stroke);
                    }
                    ConversionMode::Folder => {
                        self.render_folder_cards(ui, is_running, drop_stroke);
                    }
                }

                ui.add_space(12.0);

                // Karta jakości
                egui::Frame::group(ui.style())
                    .corner_radius(10.0)
                    .inner_margin(14.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("3. Vorbis quality:").strong());
                            ui.label(
                                egui::RichText::new(format!(
                                    "{:.2} — {}",
                                    self.quality,
                                    Self::quality_label(self.quality)
                                ))
                                .color(egui::Color32::from_rgb(129, 140, 248)),
                            );
                        });
                        ui.add_space(6.0);
                        ui.add_enabled(
                            !is_running,
                            egui::Slider::new(&mut self.quality, -0.2..=1.0)
                                .step_by(0.05)
                                .show_value(false),
                        );
                    });

                ui.add_space(18.0);

                // Główny przycisk konwersji
                let can_convert = match self.mode {
                    ConversionMode::SingleFile => self.input_path.is_some() && !is_running,
                    ConversionMode::Folder => self.input_dir.is_some() && !is_running,
                };
                let button_label = if is_running {
                    "Converting..."
                } else {
                    match self.mode {
                        ConversionMode::SingleFile => "Convert to OGG",
                        ConversionMode::Folder => "Convert folder to OGG",
                    }
                };

                ui.vertical_centered(|ui| {
                    let convert_btn = egui::Button::new(
                        egui::RichText::new(button_label)
                            .size(16.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(if can_convert {
                        egui::Color32::from_rgb(79, 70, 229)
                    } else {
                        egui::Color32::from_gray(65)
                    })
                    .corner_radius(8.0)
                    .min_size(egui::vec2(240.0, 42.0));

                    if ui.add_enabled(can_convert, convert_btn).clicked() {
                        match self.mode {
                            ConversionMode::SingleFile => self.start_file_conversion(ctx),
                            ConversionMode::Folder => self.start_folder_conversion(ctx),
                        }
                    }
                });

                ui.add_space(16.0);

                // Status / wynik
                match &self.state {
                    ConversionState::Idle => {}
                    ConversionState::RunningFile { .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Decoding MP3 and writing the OGG Vorbis stream...");
                        });
                    }
                    ConversionState::RunningFolder { progress, .. } => {
                        let (fraction, text) = match progress {
                            Some(p) if p.total > 0 => (
                                p.completed as f32 / p.total as f32,
                                format!("Processing {}/{}: {}", p.completed, p.total, p.current_file),
                            ),
                            _ => (0.0, "Scanning folder and preparing conversion...".to_string()),
                        };
                        ui.add(egui::ProgressBar::new(fraction).show_percentage());
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(text);
                        });
                    }
                    ConversionState::DoneFile { stats, output_path } => {
                        Self::render_status_card(
                            ui,
                            egui::Color32::from_rgb(16, 185, 129),
                            "Conversion completed successfully!",
                            |ui| {
                                ui.label(format!(
                                    "Audio: {} Hz • {} channels • {:.2} s",
                                    stats.sample_rate,
                                    stats.channels,
                                    stats.duration_secs()
                                ));
                                ui.add_space(8.0);
                                if ui.button("Show file in Explorer").clicked() {
                                    let _ = Command::new("explorer")
                                        .arg(format!("/select,{}", output_path.display()))
                                        .spawn();
                                }
                            },
                        );
                    }
                    ConversionState::DoneFolder {
                        summary,
                        output_dir,
                    } => {
                        let all_ok = summary.failed.is_empty();
                        let accent = if all_ok {
                            egui::Color32::from_rgb(16, 185, 129)
                        } else {
                            egui::Color32::from_rgb(245, 158, 11)
                        };
                        let title = if all_ok {
                            "Folder conversion completed successfully!"
                        } else {
                            "Folder conversion completed with warnings"
                        };
                        Self::render_status_card(ui, accent, title, |ui| {
                            ui.label(format!(
                                "Converted: {} of {} files",
                                summary.succeeded, summary.total
                            ));

                            if !summary.failed.is_empty() {
                                ui.add_space(4.0);
                                for (path, err) in summary.failed.iter().take(3) {
                                    ui.label(
                                        egui::RichText::new(format!("• {}: {}", path.display(), err))
                                            .small()
                                            .color(egui::Color32::from_rgb(248, 113, 113)),
                                    );
                                }
                                if summary.failed.len() > 3 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "...and {} more errors",
                                            summary.failed.len() - 3
                                        ))
                                        .small(),
                                    );
                                }
                            }

                            ui.add_space(8.0);
                            if ui.button("Open folder in Explorer").clicked() {
                                let _ = Command::new("explorer").arg(output_dir).spawn();
                            }
                        });
                    }
                    ConversionState::Error(err) => {
                        Self::render_status_card(
                            ui,
                            egui::Color32::from_rgb(239, 68, 68),
                            "Conversion error",
                            |ui| {
                                ui.label(err);
                            },
                        );
                    }
                }
            });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 540.0])
            .with_min_inner_size([480.0, 480.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "MP3 to OGG Converter",
        options,
        Box::new(|_cc| Ok(Box::new(Mp3ToOggApp::default()))),
    )
}
