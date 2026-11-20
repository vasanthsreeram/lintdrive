//! The folder sync screen: connect this computer, choose folders, see their state.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32, RichText, Stroke};
use lintdrive_sync::remote::{self, Challenge, Exchange, Remote};
use lintdrive_sync::state::{Session, config_dir};
use lintdrive_sync::{Engine, FolderStatus, Health};

use crate::{GRAY, INK, LINE, primary_button};

const GREEN: Color32 = Color32::from_rgb(28, 120, 70);
const RED: Color32 = Color32::from_rgb(170, 40, 40);

enum Pairing {
    Idle,
    Starting,
    Waiting(Challenge),
    Failed(String),
}

enum PairUpdate {
    Code(Challenge),
    Approved(Session),
    Failed(String),
}

pub struct Folders {
    context: egui::Context,
    config: Option<PathBuf>,
    session: Option<Session>,
    engine: Option<Engine>,
    pairing: Pairing,
    pair_updates: Option<Receiver<PairUpdate>>,
    cancel_pairing: Arc<AtomicBool>,
    portal: String,
    notice: Option<(String, bool)>,
}

impl Folders {
    pub fn new(context: &egui::Context) -> Self {
        let config = config_dir();
        let session = config.as_deref().and_then(Session::load);
        let portal = std::env::var("LINTDRIVE_PORTAL_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| remote::DEFAULT_PORTAL.to_owned());
        let mut folders = Self {
            context: context.clone(),
            config,
            session,
            engine: None,
            pairing: Pairing::Idle,
            pair_updates: None,
            cancel_pairing: Arc::new(AtomicBool::new(false)),
            portal,
            notice: None,
        };
        folders.start_engine();
        folders
    }

    fn remote(&self) -> Option<Remote> {
        let session = self.session.as_ref()?;
        let origin = remote::portal_origin(&session.origin).ok()?;
        Some(Remote::new(origin, session.token.clone()))
    }

    fn start_engine(&mut self) {
        let Some(config) = self.config.clone() else {
            return;
        };
        let device = self
            .session
            .as_ref()
            .map_or_else(lintdrive_sync::device_name, |s| s.device.clone());
        let context = self.context.clone();
        self.engine = Some(Engine::start(config, device, self.remote(), move || {
            context.request_repaint()
        }));
    }

    fn start_pairing(&mut self) {
        let origin = match remote::portal_origin(&self.portal) {
            Ok(origin) => origin,
            Err(error) => {
                self.pairing = Pairing::Failed(error.to_string());
                return;
            }
        };
        let (send, updates) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_pairing = cancel.clone();
        self.pair_updates = Some(updates);
        self.pairing = Pairing::Starting;
        let context = self.context.clone();
        let label = lintdrive_sync::device_name();
        std::thread::spawn(move || {
            let update = (|| {
                let challenge =
                    remote::start_pairing(&origin, &label).map_err(|e| e.to_string())?;
                let _ = webbrowser::open(&challenge.approval_url());
                let _ = send.send(PairUpdate::Code(challenge.clone()));
                context.request_repaint();
                let deadline = Instant::now() + Duration::from_secs(challenge.expires_in.min(600));
                while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(challenge.interval.clamp(1, 15)));
                    if let Exchange::Approved(token) =
                        remote::exchange(&origin, &challenge.device_code)
                            .map_err(|e| e.to_string())?
                    {
                        let origin = origin.as_str().trim_end_matches('/').to_owned();
                        return Ok(PairUpdate::Approved(Session {
                            origin,
                            token,
                            device: label,
                        }));
                    }
                }
                Err("The connection code expired. Start again.".to_owned())
            })();
            if !cancel.load(Ordering::Relaxed) {
                let _ = send.send(update.unwrap_or_else(PairUpdate::Failed));
                context.request_repaint();
            }
        });
    }

    fn sign_out(&mut self) {
        if let Some(remote) = self.remote() {
            let _ = remote.disconnect();
        }
        if let Some(config) = &self.config {
            Session::forget(config);
        }
        self.session = None;
        if let Some(engine) = &self.engine {
            engine.set_session(None);
        }
    }

    fn take_pair_updates(&mut self) {
        let Some(updates) = &self.pair_updates else {
            return;
        };
        while let Ok(update) = updates.try_recv() {
            match update {
                PairUpdate::Code(challenge) => self.pairing = Pairing::Waiting(challenge),
                PairUpdate::Failed(reason) => self.pairing = Pairing::Failed(reason),
                PairUpdate::Approved(session) => {
                    self.pairing = Pairing::Idle;
                    if let Some(config) = &self.config {
                        if let Err(error) = session.save(config) {
                            self.notice = Some((
                                format!("Connected, but could not remember the session: {error}"),
                                true,
                            ));
                        }
                    }
                    self.session = Some(session);
                    let remote = self.remote();
                    if let Some(engine) = &self.engine {
                        engine.set_session(remote);
                    }
                }
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.take_pair_updates();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Folders from this computer")
                        .size(18.0)
                        .strong(),
                );
                if let Some(session) = &self.session {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Connected as {}", session.device))
                                .size(12.0)
                                .color(GRAY),
                        );
                    });
                }
            });
            ui.add_space(6.0);
            if self.config.is_none() {
                ui.label(
                    RichText::new(
                        "Cannot find a folder for LintDrive's settings. Set HOME and start again.",
                    )
                    .color(RED),
                );
                return;
            }
            if self.session.is_none() {
                self.connect(ui);
                ui.add_space(12.0);
            } else {
                ui.label(
                    RichText::new(
                        "Everything in these folders is saved to your drive as it changes.",
                    )
                    .size(13.0)
                    .color(GRAY),
                );
                ui.add_space(10.0);
            }
            self.folder_list(ui);
        });
    }

    fn connect(&mut self, ui: &mut egui::Ui) {
        match &self.pairing {
            Pairing::Idle | Pairing::Failed(_) => {
                if let Pairing::Failed(reason) = &self.pairing {
                    ui.label(RichText::new(reason).size(13.0).color(RED));
                    ui.add_space(6.0);
                }
                ui.label(
                    RichText::new("Sign in once to save folders to your drive.")
                        .size(13.0)
                        .color(GRAY),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_button("Connect this computer")).clicked() {
                        self.start_pairing();
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.portal)
                            .desired_width(220.0)
                            .margin(egui::Margin::symmetric(8, 6)),
                    )
                    .on_hover_text("The drive's address. Change it only for a drive you host.");
                });
            }
            Pairing::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("Opening the sign-in page…")
                            .size(13.0)
                            .color(GRAY),
                    );
                });
            }
            Pairing::Waiting(challenge) => {
                let challenge = challenge.clone();
                ui.label(
                    RichText::new(
                        "Approve this computer in the page that opened. It shows this code:",
                    )
                    .size(13.0)
                    .color(GRAY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&challenge.user_code)
                        .size(26.0)
                        .strong()
                        .monospace(),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("Waiting for approval…")
                            .size(13.0)
                            .color(GRAY),
                    );
                    if ui.button("Open the page again").clicked() {
                        let _ = webbrowser::open(&challenge.approval_url());
                    }
                    if ui.button("Cancel").clicked() {
                        self.cancel_pairing.store(true, Ordering::Relaxed);
                        self.pairing = Pairing::Idle;
                    }
                });
            }
        }
    }

    fn folder_list(&mut self, ui: &mut egui::Ui) {
        let Some(engine) = &self.engine else { return };
        let folders = engine.status();
        let mut remove = None;
        let mut mirror = None;
        if folders.is_empty() {
            ui.label(
                RichText::new("No folders yet. Add one, such as Documents or Desktop.")
                    .size(13.0)
                    .color(GRAY),
            );
        }
        for folder in &folders {
            ui.add_space(4.0);
            egui::Frame::new()
                .stroke(Stroke::new(1.0_f32, LINE))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&folder.remote).size(15.0).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Remove").on_hover_text("Stop syncing. Files already on the drive stay there.").clicked() {
                                remove = Some(folder.local.clone());
                            }
                        });
                    });
                    ui.label(RichText::new(folder.local.display().to_string()).size(12.0).color(GRAY));
                    ui.add_space(4.0);
                    let (text, color) = describe(folder);
                    ui.horizontal(|ui| {
                        if matches!(folder.health, Health::Syncing { .. }) {
                            ui.spinner();
                        }
                        ui.label(RichText::new(text).size(13.0).color(color));
                    });
                    for line in details(folder) {
                        ui.label(RichText::new(line).size(12.0).color(GRAY));
                    }
                    let mut on = folder.mirror_deletes;
                    if ui
                        .checkbox(&mut on, "Also delete from the drive when I delete here")
                        .on_hover_text("Off by default: deleting a file on this computer keeps its copy on the drive.")
                        .changed()
                    {
                        mirror = Some((folder.local.clone(), on));
                    }
                });
        }
        if let Some(local) = remove {
            engine.remove(local);
        }
        if let Some((local, on)) = mirror {
            engine.set_mirror_deletes(local, on);
        }
        ui.add_space(10.0);
        let mut sign_out = false;
        let signed_in = self.session.is_some();
        let mut notice = None;
        ui.horizontal(|ui| {
            if ui.add(primary_button("Add folder")).clicked() {
                if let Some(picked) = rfd::FileDialog::new()
                    .set_title("Choose a folder to save to LintDrive")
                    .pick_folder()
                {
                    notice = Some(engine.add(picked).err().map(|reason| (reason, true)));
                }
            }
            if signed_in {
                if ui
                    .button("Sync now")
                    .on_hover_text("Check every folder again, including files the drive refused.")
                    .clicked()
                {
                    engine.rescan();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    sign_out = ui.button("Sign out").clicked();
                });
            }
        });
        if let Some(notice) = notice {
            self.notice = notice;
        }
        if sign_out {
            self.sign_out();
        }
        if let Some((notice, error)) = &self.notice {
            ui.add_space(6.0);
            ui.label(
                RichText::new(notice)
                    .size(13.0)
                    .color(if *error { RED } else { GRAY }),
            );
        }
    }
}

fn describe(folder: &FolderStatus) -> (String, Color32) {
    if let Some(problem) = &folder.problem {
        return (problem.clone(), RED);
    }
    match &folder.health {
        Health::UpToDate => {
            let files = plural(folder.files, "file");
            let when = folder
                .last_synced
                .map(ago)
                .map(|ago| format!(", checked {ago}"))
                .unwrap_or_default();
            (format!("Up to date · {files} on the drive{when}"), GREEN)
        }
        Health::Syncing { remaining: 0 } => ("Checking for changes…".into(), INK),
        Health::Syncing { remaining } => {
            (format!("Uploading {}…", plural(*remaining, "file")), INK)
        }
        Health::Retrying(reason) => (format!("{reason} Trying again shortly."), RED),
        Health::SignedOut => ("Paused until this computer is connected.".into(), GRAY),
    }
}

fn details(folder: &FolderStatus) -> Vec<String> {
    let mut lines = Vec::new();
    if folder.conflicts > 0 {
        lines.push(format!(
            "{} changed on the drive by someone else. This computer's version is saved beside it, named \"(from …)\".",
            plural(folder.conflicts, "file")
        ));
    }
    if let Some((name, reason)) = folder.refused.first() {
        let more = folder.refused.len() - 1;
        let more = if more > 0 {
            format!(" and {}", plural(more, "other file"))
        } else {
            String::new()
        };
        lines.push(format!("Not saved: {name}{more}. {reason}"));
    }
    lines
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn ago(when: SystemTime) -> String {
    let seconds = when.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    match seconds {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(14)
        .inner_margin(egui::Margin::same(19))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}
