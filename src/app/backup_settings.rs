//! Backup settings. Frames read cached metadata; filesystem work runs on workers.

use super::*;
use crate::ui::ActivationExt;
use raku_client::{Command, ResponsePayload};
use raku_protocol::backup::{
    AUTOMATIC_BACKUP_INTERVAL, BACKUP_DIR_NAME, BackupInfo, is_backup_due,
};

const AUTOMATIC_BACKUP_RETRY: u64 = 5 * 60;

pub(super) struct BackupSettings {
    latest: Option<BackupInfo>,
    focus: [FocusHandle; 4],
    automatic_task: Option<gpui::Task<()>>,
    refresh_task: Option<gpui::Task<()>>,
    loading: bool,
    dialog_open: bool,
    busy: Option<&'static str>,
    staged: bool,
    message: Option<String>,
    error: Option<String>,
}

impl BackupSettings {
    pub fn is_restoring(&self) -> bool {
        self.staged
    }

    pub fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    pub fn new(cx: &mut App) -> Self {
        Self {
            latest: None,
            focus: std::array::from_fn(|_| cx.focus_handle()),
            automatic_task: None,
            refresh_task: None,
            loading: false,
            dialog_open: false,
            busy: None,
            staged: false,
            message: None,
            error: None,
        }
    }
}

impl Raku {
    pub(super) fn schedule_automatic_backups(&mut self, cx: &mut Context<Self>) {
        self.backup_settings.automatic_task = None;
        // Dropping a task may cancel its completion while its RPC is in flight.
        self.backup_settings.busy = None;
        if self.backup_settings.staged {
            return;
        }
        let Some(directory) = self.state.backup_directory.clone() else {
            return;
        };
        let supervisor = self.daemon.clone();
        self.backup_settings.automatic_task = Some(cx.spawn(async move |this, cx| {
            let mut delay = 0;
            loop {
                if delay > 0 {
                    cx.background_executor()
                        .timer(Duration::from_secs(delay))
                        .await;
                }
                let daemon = supervisor.clone();
                let path = directory.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        match daemon.client().request(
                            Uuid::nil(),
                            Uuid::nil(),
                            Command::ReadBackup { directory: path },
                        )? {
                            ResponsePayload::Backup { backup } => Ok(backup),
                            _ => anyhow::bail!("invalid backup response"),
                        }
                    })
                    .await;
                let info = match result {
                    Ok(info) => info,
                    Err(error) => {
                        if this
                            .update(cx, |this, cx| {
                                this.backup_settings.loading = false;
                                this.backup_settings.error =
                                    Some(tr!("backup.error", error = error.to_string()));
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                        delay = AUTOMATIC_BACKUP_RETRY;
                        continue;
                    }
                };
                let due = info.as_ref().is_none_or(|info| {
                    is_backup_due(info.created_at, unix_time(), AUTOMATIC_BACKUP_INTERVAL)
                });
                if this
                    .update(cx, |this, cx| {
                        if this.backup_settings.latest != info || this.backup_settings.loading {
                            this.backup_settings.latest = info.clone();
                            this.backup_settings.loading = false;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
                let info = if due {
                    // A prompt can remain open across a daily tick. Wait without
                    // redrawing or flushing anything until it has been answered.
                    let preparation = loop {
                        match this.update(cx, |this, cx| {
                            if this.backup_settings.dialog_open
                                || this.backup_settings.busy.is_some()
                            {
                                return None;
                            }
                            this.backup_settings.refresh_task = None;
                            this.backup_settings.loading = false;
                            this.capture_current_composer_draft(cx);
                            let preparation = this.state.desktop_backup().and_then(|desktop| {
                                this.store
                                    .backup_task_save(&this.state)
                                    .map(|task_save| (desktop, task_save))
                            });
                            let preparation = preparation.map(|(desktop, task_save)| {
                                this.composer_draft_save_generation =
                                    this.composer_draft_save_generation.saturating_add(1);
                                (
                                    desktop,
                                    task_save,
                                    this.composer_drafts.clone(),
                                    this.composer_draft_store.clone(),
                                    this.composer_draft_save_generation,
                                )
                            });
                            this.backup_settings.busy = Some("backup.creating");
                            this.backup_settings.error = None;
                            this.backup_settings.message = None;
                            cx.notify();
                            Some(preparation)
                        }) {
                            Ok(Some(preparation)) => break preparation,
                            Ok(None) => {
                                cx.background_executor().timer(Duration::from_secs(1)).await
                            }
                            Err(_) => return,
                        }
                    };
                    let result = match preparation {
                        Ok((desktop, task_save, drafts, draft_store, draft_generation)) => {
                            let daemon = supervisor.clone();
                            let path = directory.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    let client = daemon.client();
                                    client.request(Uuid::nil(), Uuid::nil(), task_save)?;
                                    draft_store.save(drafts, draft_generation)?;
                                    match client.request(
                                        Uuid::nil(),
                                        Uuid::nil(),
                                        Command::CreateBackup {
                                            directory: path,
                                            desktop,
                                            max_age: AUTOMATIC_BACKUP_INTERVAL,
                                        },
                                    )? {
                                        ResponsePayload::BackupCreated { backup, created } => {
                                            Ok((backup, created))
                                        }
                                        _ => anyhow::bail!("invalid backup creation response"),
                                    }
                                })
                                .await
                        }
                        Err(error) => Err(error.into()),
                    };
                    let info = this.update(cx, |this, cx| {
                        this.backup_settings.busy = None;
                        this.backup_settings.refresh_task = None;
                        this.backup_settings.loading = false;
                        let info = match result {
                            Ok((backup, created)) => {
                                this.backup_settings.latest = Some(backup.clone());
                                if created {
                                    this.backup_settings.message = Some(tr!(
                                        "backup.created",
                                        path =
                                            directory.join(BACKUP_DIR_NAME).display().to_string()
                                    ));
                                }
                                Some(backup)
                            }
                            Err(error) => {
                                this.backup_settings.error =
                                    Some(tr!("backup.error", error = error.to_string()));
                                None
                            }
                        };
                        cx.notify();
                        info
                    });
                    match info {
                        Ok(Some(info)) => info,
                        Ok(None) => {
                            delay = AUTOMATIC_BACKUP_RETRY;
                            continue;
                        }
                        Err(_) => return,
                    }
                } else {
                    info.unwrap()
                };
                // Re-read hourly, including after sleep and clock adjustments.
                delay = info
                    .created_at
                    .saturating_add(AUTOMATIC_BACKUP_INTERVAL)
                    .saturating_sub(unix_time())
                    .clamp(1, 60 * 60);
            }
        }));
    }

    pub(super) fn refresh_backups(&mut self, cx: &mut Context<Self>) {
        self.backup_settings.refresh_task = None;
        if self.backup_settings.busy.is_some() || self.backup_settings.staged {
            return;
        }
        let Some(directory) = self.state.backup_directory.clone() else {
            return;
        };
        self.backup_settings.loading = true;
        let supervisor = self.daemon.clone();
        self.backup_settings.refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match supervisor.client().request(
                        Uuid::nil(),
                        Uuid::nil(),
                        Command::ReadBackup { directory },
                    )? {
                        ResponsePayload::Backup { backup } => Ok(backup),
                        _ => anyhow::bail!("invalid backup response"),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.backup_settings.loading = false;
                match result {
                    Ok(latest) => this.backup_settings.latest = latest,
                    Err(error) => {
                        this.backup_settings.error =
                            Some(tr!("backup.error", error = error.to_string()))
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn choose_backup_directory(&mut self, cx: &mut Context<Self>) {
        if self.backup_settings.busy.is_some()
            || self.backup_settings.staged
            || self.backup_settings.dialog_open
        {
            return;
        }
        self.backup_settings.dialog_open = true;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("backup.choose_directory").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let _ = this.update(cx, |this, cx| {
                this.backup_settings.dialog_open = false;
                if let Ok(Ok(Some(paths))) = result
                    && let Some(path) = paths.into_iter().next()
                {
                    this.backup_settings.automatic_task = None;
                    this.backup_settings.refresh_task = None;
                    this.backup_settings.busy = None;
                    this.state.backup_directory = Some(path);
                    this.backup_settings.latest = None;
                    this.backup_settings.loading = true;
                    this.backup_settings.message = None;
                    this.backup_settings.error = None;
                    this.save();
                    this.refresh_backups(cx);
                    this.schedule_automatic_backups(cx);
                }
            });
        })
        .detach();
    }

    fn turn_off_backups(&mut self, cx: &mut Context<Self>) {
        if self.backup_settings.busy.is_some()
            || self.backup_settings.staged
            || self.backup_settings.dialog_open
            || self.state.backup_directory.is_none()
        {
            return;
        }
        self.backup_settings.automatic_task = None;
        self.backup_settings.refresh_task = None;
        self.backup_settings.busy = None;
        self.state.backup_directory = None;
        self.backup_settings.latest = None;
        self.backup_settings.loading = false;
        self.backup_settings.message = None;
        self.backup_settings.error = None;
        self.save();
        cx.notify();
    }

    fn reveal_backup_directory(&self, cx: &App) {
        if let Some(directory) = self.state.backup_directory.as_ref() {
            crate::platform::reveal_in_file_manager(directory, cx);
        }
    }

    fn confirm_latest_backup_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.backup_settings.busy.is_some()
            || self.backup_settings.loading
            || self.backup_settings.staged
            || self.backup_settings.dialog_open
            || self.backup_settings.latest.is_none()
        {
            return;
        }
        let Some(directory) = self.state.backup_directory.clone() else {
            return;
        };
        let detail = tr!(
            "backup.confirm_detail",
            path = directory.join(BACKUP_DIR_NAME).display().to_string()
        );
        self.backup_settings.dialog_open = true;
        let receiver = window.prompt(
            gpui::PromptLevel::Warning,
            &tr!("backup.confirm_title"),
            Some(&detail),
            &[
                tr!("common.cancel").as_str(),
                tr!("backup.restore_and_relaunch").as_str(),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let _ = this.update(cx, |this, cx| {
                this.backup_settings.dialog_open = false;
                if result.ok() == Some(1) {
                    this.stage_backup_restore(directory, cx);
                }
            });
        })
        .detach();
    }

    fn stage_backup_restore(&mut self, directory: PathBuf, cx: &mut Context<Self>) {
        if self.backup_settings.busy.is_some() || self.backup_settings.staged {
            return;
        }
        self.backup_settings.automatic_task = None;
        self.backup_settings.refresh_task = None;
        self.backup_settings.loading = false;
        self.backup_settings.staged = true;
        self.backup_settings.busy = Some("backup.preparing_restore");
        self.backup_settings.error = None;
        self.backup_settings.message = None;
        let supervisor = self.daemon.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = (|| {
                        let backup = match supervisor.client().request(
                            Uuid::nil(),
                            Uuid::nil(),
                            Command::StageRestore { directory },
                        )? {
                            ResponsePayload::RestoreStaged { backup } => backup,
                            _ => anyhow::bail!("invalid backup restore response"),
                        };
                        raku_client::restore::validate_staged()?;
                        supervisor.shutdown_for_relaunch()?;
                        Ok(backup)
                    })();
                    if result.is_err() {
                        let _ = std::fs::remove_dir_all(raku_client::restore::staged_directory());
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.backup_settings.busy = None;
                match result {
                    Ok(backup) => {
                        this.backup_settings.latest = Some(backup);
                        this.backup_settings.message = Some(tr!("backup.relaunching"));
                        cx.restart();
                    }
                    Err(error) => {
                        this.backup_settings.staged = false;
                        this.backup_settings.error =
                            Some(tr!("backup.error", error = error.to_string()));
                        this.schedule_automatic_backups(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_backup_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let ui = &self.backup_settings;
        let unavailable = ui.busy.is_some() || ui.staged;
        let directory = self
            .state
            .backup_directory
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| tr!("backup.no_directory"));
        let choose = backup_button(
            "backup-directory",
            tr!("backup.choose_directory"),
            &ui.focus[0],
            unavailable,
            theme,
        )
        .on_activation(cx, |this, _, cx| this.choose_backup_directory(cx));
        let reveal = backup_button(
            "backup-reveal",
            crate::platform::reveal_label(),
            &ui.focus[1],
            self.state.backup_directory.is_none(),
            theme,
        )
        .on_activation(cx, |this, _, cx| this.reveal_backup_directory(cx));
        let turn_off = backup_button(
            "backup-turn-off",
            tr!("backup.turn_off"),
            &ui.focus[3],
            unavailable || self.state.backup_directory.is_none(),
            theme,
        )
        .on_activation(cx, |this, _, cx| this.turn_off_backups(cx));
        let restore = backup_button(
            "backup-restore",
            tr!("backup.restore"),
            &ui.focus[2],
            unavailable || ui.loading || ui.latest.is_none(),
            theme,
        )
        .on_activation(cx, |this, window, cx| {
            this.confirm_latest_backup_restore(window, cx)
        });
        let mut latest = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .line_height(sp(18.0))
            .text_color(theme.text_secondary);
        if ui.loading {
            latest = latest.child(tr!("backup.loading"));
        } else if let Some(backup) = &ui.latest {
            let date = DateTime::from_timestamp(backup.created_at as i64, 0)
                .map(|date| {
                    date.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            latest = latest
                .child(
                    div()
                        .text_size(sp(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(tr!("backup.latest")),
                )
                .child(date)
                .child(tr!(
                    "backup.snapshot_detail",
                    projects = backup.project_count,
                    sessions = backup.session_count,
                    size = backup_size(backup.size_bytes)
                ));
        } else {
            latest = latest.child(tr!("backup.empty"));
        }
        div()
            .pt(px(15.0))
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(19.0))
                    .text_color(theme.text_secondary)
                    .child(tr!("backup.description")),
            )
            .child(
                div()
                    .p(px(16.0))
                    .rounded(px(10.0))
                    .bg(theme.settings_card())
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(sp(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!("backup.directory")),
                    )
                    .child(
                        div()
                            .text_size(sp(12.0))
                            .line_height(sp(18.0))
                            .text_color(theme.text_secondary)
                            .child(directory),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .flex_wrap()
                            .child(choose)
                            .child(reveal)
                            .child(restore)
                            .child(turn_off),
                    )
                    .child(div().h(px(1.0)).bg(theme.border))
                    .child(
                        div()
                            .text_size(sp(12.0))
                            .line_height(sp(18.0))
                            .text_color(theme.text_secondary)
                            .child(tr!("backup.automatic_description")),
                    ),
            )
            .child(latest)
            .when_some(ui.busy, |page, key| {
                page.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_secondary)
                        .child(tr!(key)),
                )
            })
            .when_some(ui.message.as_ref(), |page, message| {
                page.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(19.0))
                        .text_color(theme.text_secondary)
                        .child(message.clone()),
                )
            })
            .when_some(ui.error.as_ref(), |page, error| {
                page.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(19.0))
                        .text_color(theme.danger)
                        .child(error.clone()),
                )
            })
            .into_any_element()
    }
}

fn backup_button(
    id: &'static str,
    label: String,
    focus: &FocusHandle,
    disabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .track_focus(focus)
        .tab_index(0)
        .min_h(px(32.0))
        .px(px(12.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(theme.border_strong)
        .flex()
        .items_center()
        .cursor_default()
        .text_size(sp(SMALL_UI_FONT_SIZE))
        .text_color(theme.text_secondary)
        .focus_visible(|style| style.border_color(theme.accent))
        .when(disabled, |style| style.opacity(0.45))
        .when(!disabled, |style| {
            style
                .hover(|style| style.bg(theme.overlay))
                .active(|style| style.bg(theme.overlay_strong))
        })
        .child(label)
}

fn backup_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}
