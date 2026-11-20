#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod drive;
mod folders;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};

use drive::{Action, Phase, Update};
use eframe::egui::{self, Color32, RichText, Stroke};
use lintdrive_core::MountCache;

pub(crate) const INK: Color32 = Color32::from_rgb(23, 23, 24);
pub(crate) const GRAY: Color32 = Color32::from_rgb(91, 91, 97);
pub(crate) const LINE: Color32 = Color32::from_rgb(220, 220, 225);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([620.0, 600.0])
            .with_min_inner_size([460.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "LintDrive",
        options,
        Box::new(|context| Ok(Box::new(Desktop::new(&context.egui_ctx)))),
    )
}

struct Desktop {
    folders: folders::Folders,
    actions: Sender<Action>,
    updates: Receiver<Update>,
    phase: Phase,
    notice: String,
    connection_configured: bool,
    mount_point: String,
    cache: MountCache,
    close_after_unmount: bool,
    screenshot: Option<(PathBuf, std::time::Instant, bool)>,
}

impl Desktop {
    fn new(context: &egui::Context) -> Self {
        let mut visuals = egui::Visuals::light();
        visuals.override_text_color = Some(INK);
        visuals.extreme_bg_color = Color32::WHITE;
        context.set_visuals(visuals);

        let binary = std::env::var_os("LINTDRIVE_JUICEFS_BIN")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(bundled_juicefs)
            .unwrap_or_else(|| PathBuf::from("juicefs"));
        let metadata_endpoint = std::env::var("LINTDRIVE_METADATA_ENDPOINT")
            .ok()
            .filter(|endpoint| !endpoint.trim().is_empty());
        let connection_configured = metadata_endpoint.is_some();
        let (actions, updates) = drive::start(context.clone(), binary, metadata_endpoint);
        let mount_point = std::env::var("LINTDRIVE_MOUNT_POINT").unwrap_or_else(|_| {
            if cfg!(windows) {
                "L:".into()
            } else {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join("LintDrive").display().to_string())
                    .unwrap_or_default()
            }
        });

        Self {
            folders: folders::Folders::new(context),
            actions,
            updates,
            phase: Phase::Idle,
            notice: "Check JuiceFS before connecting a drive.".to_owned(),
            connection_configured,
            mount_point,
            cache: MountCache::default(),
            close_after_unmount: false,
            // For docs: LINTDRIVE_SCREENSHOT=file.bmp saves the window after 4 seconds.
            screenshot: std::env::var_os("LINTDRIVE_SCREENSHOT")
                .map(|path| (PathBuf::from(path), std::time::Instant::now(), false)),
        }
    }

    fn perform(&mut self, action: Action, pending: &str) {
        if self.actions.send(action).is_ok() {
            self.phase = Phase::Busy;
            self.notice = pending.to_owned();
        } else {
            self.notice = "The drive service stopped. Restart LintDrive to reconnect.".to_owned();
        }
    }
}

impl eframe::App for Desktop {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.take_screenshot(context);
        while let Ok(update) = self.updates.try_recv() {
            if self.phase == Phase::Busy && !update.command_finished {
                continue;
            }
            self.phase = update.phase;
            self.notice = update.notice;
            if self.close_after_unmount && self.phase != Phase::Stopping {
                self.close_after_unmount = false;
                if self.phase == Phase::Idle {
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        if context.input(|input| input.viewport().close_requested()) {
            match self.phase {
                Phase::Idle => {}
                Phase::Busy | Phase::Stopping => {
                    context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.close_after_unmount |= self.phase == Phase::Stopping;
                }
                Phase::Starting | Phase::Mounted => {
                    context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.perform(Action::Unmount, "Disconnecting drive…");
                    self.close_after_unmount = self.phase == Phase::Busy;
                }
            }
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(247, 247, 249))
                    .inner_margin(egui::Margin::same(28)),
            )
            .show(context, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading(RichText::new("LintDrive").size(32.0).strong());
                    ui.add_space(20.0);

                    self.folders.show(ui);
                    ui.add_space(18.0);

                    egui::CollapsingHeader::new(
                        RichText::new("Mount a volume you host")
                            .size(14.0)
                            .color(GRAY),
                    )
                    .default_open(self.phase != Phase::Idle)
                    .show(ui, |ui| {
                        self.connection_card(ui);
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if matches!(self.phase, Phase::Busy | Phase::Starting | Phase::Stopping)
                            {
                                ui.spinner();
                            }
                            ui.label(RichText::new(&self.notice).size(13.0).color(GRAY));
                        });
                    });
                });
            });
    }
}

impl Desktop {
    fn connection_card(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .fill(Color32::WHITE)
            .stroke(Stroke::new(1.0_f32, LINE))
            .corner_radius(14)
            .inner_margin(egui::Margin::same(19))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Drive connection").size(18.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(self.phase.label()).size(12.0).color(GRAY));
                    });
                });
                ui.add_space(11.0);
                ui.label(RichText::new("Metadata connection").strong());
                let endpoint_hint = if self.connection_configured {
                    "Endpoint supplied by the launch environment."
                } else {
                    "Set LINTDRIVE_METADATA_ENDPOINT before launching."
                };
                ui.label(RichText::new(endpoint_hint).color(GRAY).size(13.0));
                ui.add_space(13.0);

                ui.label(RichText::new("Mount location").strong());
                let path_hint = if cfg!(windows) {
                    "An available drive letter, such as L:"
                } else {
                    "An absolute folder path"
                };
                ui.add_enabled(
                    self.phase == Phase::Idle,
                    egui::TextEdit::singleline(&mut self.mount_point)
                        .hint_text(path_hint)
                        .desired_width(ui.available_width())
                        .margin(egui::Margin::symmetric(9, 7)),
                );
                ui.add_space(15.0);

                ui.add_enabled(
                    self.phase == Phase::Idle,
                    egui::Checkbox::new(&mut self.cache.file_opens, "Cache repeated file opens"),
                )
                .on_hover_text("On by default. Another device's edit can take up to a second to appear.");
                if cfg!(target_os = "linux") {
                    ui.add_enabled(
                        self.phase == Phase::Idle,
                        egui::Checkbox::new(
                            &mut self.cache.directory_listings,
                            "Cache directory listings",
                        ),
                    )
                    .on_hover_text("On by default. A new file from another device appears within about a second.");
                    if !self.cache.directory_listings || !self.cache.file_opens {
                        ui.label(
                            RichText::new("Without caching, every listing and open asks the server first.")
                                .size(12.0)
                                .color(GRAY),
                        );
                    }
                }
                ui.add_enabled(
                    self.phase == Phase::Idle,
                    egui::Checkbox::new(
                        &mut self.cache.background_uploads,
                        "Finish uploads in the background",
                    ),
                )
                .on_hover_text("Saves return sooner. A file still uploading is lost if this computer fails first.");
                ui.add_space(12.0);

                ui.horizontal_wrapped(|ui| {
                    if self.phase == Phase::Idle {
                        let can_mount =
                            self.connection_configured && !self.mount_point.trim().is_empty();
                        if ui
                            .add_enabled(can_mount, primary_button("Mount drive"))
                            .clicked()
                        {
                            self.perform(
                                Action::Mount {
                                    path: PathBuf::from(&self.mount_point),
                                    cache: self.cache,
                                },
                                "Starting JuiceFS…",
                            );
                        }
                        if ui.button("Check JuiceFS").clicked() {
                            self.perform(Action::Check, "Checking JuiceFS…");
                        }
                    } else {
                        let can_disconnect = matches!(self.phase, Phase::Starting | Phase::Mounted);
                        if ui
                            .add_enabled(can_disconnect, primary_button("Unmount"))
                            .clicked()
                        {
                            self.perform(Action::Unmount, "Disconnecting drive…");
                        }
                        if ui
                            .add_enabled(
                                self.phase == Phase::Mounted,
                                egui::Button::new("Open folder"),
                            )
                            .clicked()
                        {
                            self.perform(Action::Open, "Opening mounted folder…");
                        }
                    }
                });
            });
    }
}

impl Desktop {
    fn take_screenshot(&mut self, context: &egui::Context) {
        let Some((path, started, requested)) = &mut self.screenshot else {
            return;
        };
        let image = context.input(|input| {
            input.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let _ = std::fs::write(&*path, bmp(&image));
            self.screenshot = None;
        } else if !*requested && started.elapsed() > std::time::Duration::from_secs(4) {
            *requested = true;
            context.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        } else {
            context.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }
}

/// A 24-bit BMP, which every image tool opens, without an image library.
fn bmp(image: &egui::ColorImage) -> Vec<u8> {
    let [width, height] = image.size;
    let row = (width * 3).div_ceil(4) * 4;
    let size = 54 + row * height;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    for value in [size as u32, 0, 54, 40, width as u32, height as u32] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    for value in [0u32, (row * height) as u32, 2835, 2835, 0, 0] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    for y in (0..height).rev() {
        let start = out.len();
        for pixel in &image.pixels[y * width..(y + 1) * width] {
            out.extend_from_slice(&[pixel.b(), pixel.g(), pixel.r()]);
        }
        out.resize(start + row, 0);
    }
    out
}

/// The NFS server shipped inside the app bundle, next to this executable.
fn bundled_juicefs() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "lintdrive-juicefs.exe"
    } else {
        "lintdrive-juicefs"
    };
    let path = std::env::current_exe().ok()?.parent()?.join(name);
    path.is_file().then_some(path)
}

pub(crate) fn primary_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
        .fill(INK)
        .corner_radius(7)
        .min_size(egui::vec2(108.0, 30.0))
}
