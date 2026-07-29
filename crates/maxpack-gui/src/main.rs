#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui;
use maxpack_core::{Archive, CancellationToken, PackOptions, Phase, Progress, UnpackOptions};
use maxpack_format::EntryKind;
use rfd::FileDialog;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 660.0])
            .with_min_inner_size([720.0, 520.0])
            .with_title("MaxPack"),
        ..Default::default()
    };

    eframe::run_native(
        "MaxPack",
        options,
        Box::new(|context| Ok(Box::new(MaxPackApp::new(context)))),
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Tab {
    #[default]
    Pack,
    Unpack,
    Inspect,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum CompressionMode {
    Fast,
    #[default]
    Max,
}

enum JobMessage {
    Progress(Progress),
    Finished(std::result::Result<String, String>),
}

struct ActiveJob {
    receiver: Receiver<JobMessage>,
    cancellation: CancellationToken,
    progress: Progress,
    label: String,
}

struct MaxPackApp {
    tab: Tab,
    compression_mode: CompressionMode,
    verify: bool,
    memory_gib: u64,
    pack_inputs: Vec<PathBuf>,
    pack_output: Option<PathBuf>,
    unpack_archive: Option<PathBuf>,
    unpack_destination: Option<PathBuf>,
    inspect_archive: Option<PathBuf>,
    active_job: Option<ActiveJob>,
    result_text: String,
}

impl MaxPackApp {
    fn new(context: &eframe::CreationContext<'_>) -> Self {
        configure_style(&context.egui_ctx);
        Self {
            tab: Tab::Pack,
            compression_mode: CompressionMode::Max,
            verify: true,
            memory_gib: 8,
            pack_inputs: Vec::new(),
            pack_output: None,
            unpack_archive: None,
            unpack_destination: None,
            inspect_archive: None,
            active_job: None,
            result_text: String::from(
                "Choose an operation above. Dropping files into this window is supported.",
            ),
        }
    }

    fn poll_job(&mut self, context: &egui::Context) {
        let mut finished = None;
        if let Some(job) = &mut self.active_job {
            while let Ok(message) = job.receiver.try_recv() {
                match message {
                    JobMessage::Progress(progress) => job.progress = progress,
                    JobMessage::Finished(result) => finished = Some(result),
                }
            }
        }

        if let Some(result) = finished {
            self.result_text = match result {
                Ok(message) => message,
                Err(error) => format!("Operation failed:\n{error}"),
            };
            self.active_job = None;
            context.request_repaint();
        } else if self.active_job.is_some() {
            context.request_repaint_after(std::time::Duration::from_millis(80));
        }
    }

    fn handle_dropped_files(&mut self, context: &egui::Context) {
        let dropped = context.input(|input| input.raw.dropped_files.clone());
        for file in dropped {
            let Some(path) = file.path else {
                continue;
            };
            match self.tab {
                Tab::Pack => push_unique(&mut self.pack_inputs, path),
                Tab::Unpack => {
                    if is_mxp(&path) {
                        self.unpack_archive = Some(path);
                    }
                }
                Tab::Inspect => {
                    if is_mxp(&path) {
                        self.inspect_archive = Some(path);
                    }
                }
            }
        }
    }

    fn start_pack(&mut self, context: &egui::Context) {
        let Some(output) = self.pack_output.clone() else {
            return;
        };
        if self.pack_inputs.is_empty() {
            return;
        }

        let inputs = self.pack_inputs.clone();
        let mode = self.compression_mode;
        let verify = self.verify;
        let memory_limit = self.memory_gib.saturating_mul(1024_u64.pow(3));
        let threads = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        self.spawn_job(context, "Packing archive", move |cancellation, progress| {
            let zstd_level = match mode {
                CompressionMode::Fast => 19,
                CompressionMode::Max => 22,
            };
            maxpack_core::pack(
                &inputs,
                &output,
                &PackOptions {
                    zstd_level,
                    verify,
                    threads,
                    memory_limit,
                },
                &cancellation,
                &progress,
            )
            .map(|summary| {
                format!(
                    "Archive created successfully.\n\nPath: {}\nEntries: {}\nInput: {}\nArchive: {}\nRatio: {:.2}%\nVerified: {}",
                    summary.output.display(),
                    summary.entries,
                    format_bytes(summary.logical_bytes),
                    format_bytes(summary.archive_bytes),
                    ratio(summary.archive_bytes, summary.logical_bytes),
                    summary.verified
                )
            })
            .map_err(|error| error.to_string())
        });
    }

    fn start_unpack(&mut self, context: &egui::Context) {
        let (Some(archive_path), Some(destination)) =
            (self.unpack_archive.clone(), self.unpack_destination.clone())
        else {
            return;
        };
        self.spawn_job(
            context,
            "Extracting archive",
            move |cancellation, progress| {
                let archive = Archive::open(&archive_path).map_err(|error| error.to_string())?;
                archive
                    .unpack(
                        &destination,
                        &UnpackOptions,
                        &cancellation,
                        &progress,
                    )
                    .map(|summary| {
                        format!(
                            "Archive extracted successfully.\n\nDestination: {}\nEntries: {}\nRestored: {}",
                            summary.destination.display(),
                            summary.entries,
                            format_bytes(summary.logical_bytes)
                        )
                    })
                    .map_err(|error| error.to_string())
            },
        );
    }

    fn start_list(&mut self, context: &egui::Context) {
        let Some(archive_path) = self.inspect_archive.clone() else {
            return;
        };
        self.spawn_job(context, "Reading archive", move |_cancellation, _progress| {
            let archive = Archive::open(&archive_path).map_err(|error| error.to_string())?;
            let info = archive.info();
            let mut output = format!(
                "{}\n\n{} entries · {} logical · {} archive\n{} zstd blocks · {} stored blocks\n\n",
                archive_path.display(),
                info.entries.len(),
                format_bytes(info.logical_bytes),
                format_bytes(info.archive_bytes),
                info.zstd_blocks,
                info.store_blocks
            );
            for entry in info.entries {
                let kind = match entry.kind {
                    EntryKind::File => "FILE",
                    EntryKind::Directory => "DIR ",
                    EntryKind::Symlink => "LINK",
                };
                output.push_str(&format!(
                    "{kind}  {:>11}  {}\n",
                    format_bytes(entry.size),
                    entry.path
                ));
            }
            Ok(output)
        });
    }

    fn start_test(&mut self, context: &egui::Context) {
        let Some(archive_path) = self.inspect_archive.clone() else {
            return;
        };
        self.spawn_job(context, "Testing archive", move |cancellation, progress| {
            let archive = Archive::open(&archive_path).map_err(|error| error.to_string())?;
            archive
                .test(&cancellation, &progress)
                .map(|summary| {
                    format!(
                        "Archive is healthy.\n\nPath: {}\nFiles checked: {}\nVerified: {}",
                        archive_path.display(),
                        summary.files,
                        format_bytes(summary.logical_bytes)
                    )
                })
                .map_err(|error| error.to_string())
        });
    }

    fn spawn_job<F>(&mut self, context: &egui::Context, label: &str, operation: F)
    where
        F: FnOnce(
                CancellationToken,
                Box<maxpack_core::ProgressCallback>,
            ) -> std::result::Result<String, String>
            + Send
            + 'static,
    {
        if self.active_job.is_some() {
            return;
        }

        let (sender, receiver) = mpsc::channel();
        let cancellation = CancellationToken::default();
        let worker_cancellation = cancellation.clone();
        let worker_context = context.clone();
        thread::spawn(move || {
            let progress_sender = sender.clone();
            let progress_context = worker_context.clone();
            let progress = Box::new(move |event: Progress| {
                let _ = progress_sender.send(JobMessage::Progress(event));
                progress_context.request_repaint();
            });
            let result = operation(worker_cancellation, progress);
            let _ = sender.send(JobMessage::Finished(result));
            worker_context.request_repaint();
        });

        self.result_text = format!("{label}…");
        self.active_job = Some(ActiveJob {
            receiver,
            cancellation,
            progress: Progress {
                phase: Phase::Scan,
                processed: 0,
                total: 0,
                stored: 0,
            },
            label: label.to_owned(),
        });
    }
}

impl eframe::App for MaxPackApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        self.poll_job(&context);
        self.handle_dropped_files(&context);

        egui::Frame::new()
            .fill(egui::Color32::from_rgb(22, 27, 38))
            .inner_margin(egui::Margin::symmetric(24, 18))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.heading(
                            egui::RichText::new("MAXPACK")
                                .size(25.0)
                                .strong()
                                .color(egui::Color32::from_rgb(98, 208, 255)),
                        );
                        ui.label(
                            egui::RichText::new("Lossless archive utility · experimental")
                                .color(egui::Color32::from_gray(165)),
                        );
                    });
                    ui.add_space(32.0);
                    tab_button(ui, &mut self.tab, Tab::Pack, "Pack");
                    tab_button(ui, &mut self.tab, Tab::Unpack, "Unpack");
                    tab_button(ui, &mut self.tab, Tab::Inspect, "Inspect");
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(14.0);
            match self.tab {
                Tab::Pack => self.pack_ui(ui, &context),
                Tab::Unpack => self.unpack_ui(ui, &context),
                Tab::Inspect => self.inspect_ui(ui, &context),
            }
            ui.add_space(18.0);
            self.status_ui(ui);
        });
    }
}

impl MaxPackApp {
    fn pack_ui(&mut self, ui: &mut egui::Ui, context: &egui::Context) {
        section_heading(ui, "1. Files and folders");
        ui.horizontal_wrapped(|ui| {
            if ui.button("＋ Add files").clicked()
                && let Some(paths) = FileDialog::new().pick_files()
            {
                for path in paths {
                    push_unique(&mut self.pack_inputs, path);
                }
            }
            if ui.button("＋ Add folder").clicked()
                && let Some(path) = FileDialog::new().pick_folder()
            {
                push_unique(&mut self.pack_inputs, path);
            }
            if !self.pack_inputs.is_empty() && ui.button("Clear").clicked() {
                self.pack_inputs.clear();
            }
            ui.label(
                egui::RichText::new("You can also drag files here")
                    .italics()
                    .color(egui::Color32::from_gray(145)),
            );
        });

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_height(112.0);
            if self.pack_inputs.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("No input selected");
                });
            } else {
                egui::ScrollArea::vertical()
                    .max_height(150.0)
                    .show(ui, |ui| {
                        let mut remove = None;
                        for (index, path) in self.pack_inputs.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(path_icon(path));
                                ui.label(elide_path(path, 86));
                                if ui.small_button("×").clicked() {
                                    remove = Some(index);
                                }
                            });
                        }
                        if let Some(index) = remove {
                            self.pack_inputs.remove(index);
                        }
                    });
            }
        });

        ui.add_space(12.0);
        section_heading(ui, "2. Output archive");
        path_picker_row(
            ui,
            "Choose archive…",
            || {
                FileDialog::new()
                    .add_filter("MaxPack archive", &["mxp"])
                    .set_file_name("archive.mxp")
                    .save_file()
            },
            &mut self.pack_output,
        );

        ui.add_space(12.0);
        section_heading(ui, "3. Compression");
        ui.horizontal(|ui| {
            ui.selectable_value(
                &mut self.compression_mode,
                CompressionMode::Fast,
                "Fast · zstd 19",
            );
            ui.selectable_value(
                &mut self.compression_mode,
                CompressionMode::Max,
                "Max · zstd 22",
            );
            ui.separator();
            ui.checkbox(&mut self.verify, "Verify after packing");
            ui.separator();
            ui.label("Memory:");
            ui.add(
                egui::DragValue::new(&mut self.memory_gib)
                    .range(1..=64)
                    .suffix(" GiB"),
            );
        });

        ui.add_space(16.0);
        let ready =
            !self.pack_inputs.is_empty() && self.pack_output.is_some() && self.active_job.is_none();
        if ui
            .add_enabled(
                ready,
                egui::Button::new(egui::RichText::new("Create archive").strong())
                    .min_size([180.0, 38.0].into()),
            )
            .clicked()
        {
            self.start_pack(context);
        }
    }

    fn unpack_ui(&mut self, ui: &mut egui::Ui, context: &egui::Context) {
        section_heading(ui, "Archive");
        path_picker_row(
            ui,
            "Choose .mxp archive…",
            || {
                FileDialog::new()
                    .add_filter("MaxPack archive", &["mxp"])
                    .pick_file()
            },
            &mut self.unpack_archive,
        );
        ui.add_space(14.0);
        section_heading(ui, "Destination folder");
        path_picker_row(
            ui,
            "Choose destination…",
            || FileDialog::new().pick_folder(),
            &mut self.unpack_destination,
        );
        ui.add_space(18.0);
        let ready = self.unpack_archive.is_some()
            && self.unpack_destination.is_some()
            && self.active_job.is_none();
        if ui
            .add_enabled(
                ready,
                egui::Button::new(egui::RichText::new("Extract archive").strong())
                    .min_size([180.0, 38.0].into()),
            )
            .clicked()
        {
            self.start_unpack(context);
        }
    }

    fn inspect_ui(&mut self, ui: &mut egui::Ui, context: &egui::Context) {
        section_heading(ui, "Archive");
        path_picker_row(
            ui,
            "Choose or drop .mxp archive…",
            || {
                FileDialog::new()
                    .add_filter("MaxPack archive", &["mxp"])
                    .pick_file()
            },
            &mut self.inspect_archive,
        );
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let ready = self.inspect_archive.is_some() && self.active_job.is_none();
            if ui
                .add_enabled(
                    ready,
                    egui::Button::new("List contents").min_size([140.0, 36.0].into()),
                )
                .clicked()
            {
                self.start_list(context);
            }
            if ui
                .add_enabled(
                    ready,
                    egui::Button::new("Test integrity").min_size([140.0, 36.0].into()),
                )
                .clicked()
            {
                self.start_test(context);
            }
        });
    }

    fn status_ui(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        if let Some(job) = &self.active_job {
            let fraction = if job.progress.total == 0 {
                0.0
            } else {
                (job.progress.processed as f32 / job.progress.total as f32).clamp(0.0, 1.0)
            };
            ui.horizontal(|ui| {
                ui.spinner();
                ui.strong(&job.label);
                ui.label(phase_label(job.progress.phase));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        job.cancellation.cancel();
                    }
                });
            });
            ui.add(
                egui::ProgressBar::new(fraction)
                    .animate(true)
                    .show_percentage()
                    .text(format!(
                        "{} / {}",
                        format_bytes(job.progress.processed),
                        format_bytes(job.progress.total)
                    )),
            );
        }

        ui.add_space(8.0);
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(19, 23, 32))
            .inner_margin(12)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(190.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.result_text)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY)
                                .interactive(false),
                        );
                    });
            });
    }
}

fn configure_style(context: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(28, 139, 194);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(41, 113, 148);
    visuals.selection.bg_fill = egui::Color32::from_rgb(24, 118, 166);
    context.set_visuals(visuals);
}

fn tab_button(ui: &mut egui::Ui, selected: &mut Tab, tab: Tab, label: &str) {
    if ui
        .selectable_label(*selected == tab, egui::RichText::new(label).size(16.0))
        .clicked()
    {
        *selected = tab;
    }
}

fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .strong()
            .size(15.0)
            .color(egui::Color32::from_rgb(195, 220, 235)),
    );
}

fn path_picker_row<F>(ui: &mut egui::Ui, button_text: &str, picker: F, target: &mut Option<PathBuf>)
where
    F: FnOnce() -> Option<PathBuf>,
{
    let current = target
        .as_deref()
        .map(|path| elide_path(path, 92))
        .unwrap_or_else(|| String::from("Nothing selected"));
    ui.horizontal(|ui| {
        if ui.button(button_text).clicked()
            && let Some(path) = picker()
        {
            *target = Some(path);
        }
        ui.label(current);
    });
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn is_mxp(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mxp"))
}

fn path_icon(path: &Path) -> &'static str {
    if path.is_dir() { "▣" } else { "▪" }
}

fn elide_path(path: &Path, max_chars: usize) -> String {
    let text = path.display().to_string();
    if text.chars().count() <= max_chars {
        return text;
    }
    let keep = max_chars.saturating_sub(1);
    let suffix: String = text
        .chars()
        .rev()
        .take(keep)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("…{suffix}")
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Scan => "Scanning",
        Phase::Pack => "Compressing",
        Phase::Verify => "Verifying",
        Phase::Unpack => "Extracting",
        Phase::Test => "Testing",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn ratio(stored: u64, logical: u64) -> f64 {
    if logical == 0 {
        0.0
    } else {
        stored as f64 * 100.0 / logical as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_and_long_paths() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert!(elide_path(Path::new("a/very/long/path/to/archive.mxp"), 12).starts_with('…'));
    }

    #[test]
    fn recognizes_archive_extension_case_insensitively() {
        assert!(is_mxp(Path::new("archive.MXP")));
        assert!(!is_mxp(Path::new("archive.zip")));
    }
}
