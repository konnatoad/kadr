use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use egui::{RichText, Stroke};

use crate::ui::folders_dialog::{mono, open_button, plain_action};
use crate::ui::widgets::theme;

const ISSUES_URL: &str = "https://github.com/konnatoad/installer/issues/new";

pub struct CrashReportDialog {
    report: Option<PathBuf>,
    status: Option<String>,
}

impl CrashReportDialog {
    pub fn new(report: Option<PathBuf>) -> Self {
        Self {
            report,
            status: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.report.is_some()
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let Some(report) = self.report.clone() else {
            return;
        };
        let name = report
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let heading = if name.starts_with("diag-") {
            "kadr recorded a problem last time"
        } else {
            "kadr crashed last time"
        };
        let mut dismiss = false;

        egui::Window::new("crash_report_dialog")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .inner_margin(egui::Margin::same(22i8)),
            )
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .min_width(420.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("report")
                        .font(mono(10.5))
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(2.0);
                ui.label(RichText::new(heading).font(mono(15.0)).color(theme::TEXT));
                ui.add_space(16.0);
                ui.label(RichText::new(name).font(mono(12.0)).color(theme::TEXT_DIM));
                ui.add_space(6.0);
                ui.label(
                    RichText::new("The report contains file paths from this computer.")
                        .font(mono(11.0))
                        .color(theme::TEXT_MUTED),
                );
                if let Some(status) = &self.status {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(status)
                            .font(mono(11.0))
                            .color(theme::ACCENT_TEXT),
                    );
                }

                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    if open_button(ui, "Copy report", true) {
                        self.status = Some(match std::fs::read_to_string(&report) {
                            Ok(text) => {
                                ui.ctx().copy_text(text);
                                String::from("Copied to the clipboard.")
                            }
                            Err(e) => format!("Could not read the report: {e}"),
                        });
                    }
                    if plain_action(ui, "Open folder", theme::TEXT_DIM)
                        && let Some(dir) = report.parent()
                    {
                        self.status = open_folder(dir).err();
                    }
                    if plain_action(ui, "Report on GitHub", theme::TEXT_DIM) {
                        self.status = Some(match std::fs::read_to_string(&report) {
                            Ok(text) => {
                                let url = issue_url(&text);
                                ui.ctx().copy_text(text);
                                match open_url(&url) {
                                    Ok(()) => {
                                        String::from("Report copied. Paste it into the issue.")
                                    }
                                    Err(e) => e,
                                }
                            }
                            Err(e) => format!("Could not read the report: {e}"),
                        });
                    }
                    if plain_action(ui, "Dismiss", theme::TEXT_MUTED) {
                        dismiss = true;
                    }
                });
            });

        if dismiss {
            self.report = None;
        }
    }
}

fn open_folder(dir: &Path) -> Result<(), String> {
    let program = if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    spawn(program, &[dir.as_os_str()])
}

fn open_url(url: &str) -> Result<(), String> {
    if cfg!(windows) {
        spawn(
            "rundll32",
            &[OsStr::new("url.dll,FileProtocolHandler"), OsStr::new(url)],
        )
    } else {
        spawn("xdg-open", &[OsStr::new(url)])
    }
}

fn spawn(program: &str, args: &[&OsStr]) -> Result<(), String> {
    Command::new(program)
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not run {program}: {e}"))
}

fn issue_url(report: &str) -> String {
    let safe: Vec<&str> = report
        .lines()
        .filter(|line| {
            ["kadr ", "build:", "kind ", "exception "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();
    let kind = safe
        .iter()
        .find(|line| line.starts_with("kind "))
        .and_then(|line| line.split_once(':'))
        .map_or("unknown", |(_, value)| value.trim());
    let title = format!("Crash report: {kind}");
    let body = format!(
        "```\n{}\n```\n\nPaste the full report here (it is on your clipboard):\n",
        safe.join("\n")
    );
    format!(
        "{ISSUES_URL}?title={}&body={}",
        encode(&title),
        encode(&body)
    )
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
