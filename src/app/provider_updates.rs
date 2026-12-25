//! Updating provider CLIs from the Providers settings page.

use anyhow::bail;
use gpui::Task;
use raku_client::{Command, ResponsePayload};

use super::*;
use crate::model::cli_version_is_newer;

#[derive(Default)]
pub(super) struct ProviderUpdates {
    /// Newest published version per provider. A missing key means the lookup
    /// has not succeeded yet.
    latest: HashMap<ProviderKind, String>,
    checking: HashSet<ProviderKind>,
    updating: HashSet<ProviderKind>,
}

impl Raku {
    /// Look up the newest release of every installed CLI, off-thread. A failed
    /// lookup, such as while offline, offers no update.
    pub(super) fn check_provider_updates(&mut self, cx: &mut Context<Self>) {
        for provider in ProviderKind::ALL {
            if !self.provider_updates.checking.insert(provider) {
                continue;
            }
            let command = Command::FetchProviderLatestVersion {
                provider,
                binary_override: self.state.provider_binary_overrides.get(&provider).cloned(),
            };
            let lookup = self.request_provider_version(command, cx);
            cx.spawn(async move |this, cx| {
                let latest = lookup.await;
                let _ = this.update(cx, |this, cx| {
                    this.provider_updates.checking.remove(&provider);
                    if let Ok(latest) = latest {
                        this.provider_updates.latest.insert(provider, latest);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The version `provider` can be updated to, if it is behind.
    pub(super) fn available_provider_update(&self, provider: ProviderKind) -> Option<&str> {
        let current = self.provider_versions.get(&provider)?.as_deref()?;
        self.provider_updates
            .latest
            .get(&provider)
            .map(String::as_str)
            .filter(|latest| cli_version_is_newer(latest, current))
    }

    pub(super) fn provider_updating(&self, provider: ProviderKind) -> bool {
        self.provider_updates.updating.contains(&provider)
    }

    pub(super) fn update_provider(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        if !self.provider_updates.updating.insert(provider) {
            return;
        }
        let command = Command::UpdateProvider {
            provider,
            binary_override: self.state.provider_binary_overrides.get(&provider).cloned(),
        };
        let update = self.request_provider_version(command, cx);
        cx.spawn(async move |this, cx| {
            let result = update.await;
            let _ = this.update(cx, |this, cx| {
                this.provider_updates.updating.remove(&provider);
                let name = provider.display_name();
                match result {
                    Ok(version) => {
                        let previous = this
                            .provider_versions
                            .insert(provider, Some(version.clone()))
                            .flatten();
                        if previous.as_ref() == Some(&version) {
                            this.show_info_toast(tr!(
                                "providers.update_unchanged",
                                provider = name,
                                version = version
                            ));
                        } else {
                            this.show_success_toast(tr!(
                                "providers.updated",
                                provider = name,
                                version = version
                            ));
                        }
                    }
                    Err(error) => this.show_toast(tr!(
                        "providers.update_failed",
                        provider = name,
                        error = error.to_string()
                    )),
                }
                // The binary may have moved, and a new release often brings
                // new models.
                this.refresh_provider_detection(Some(provider));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_provider_version(
        &self,
        command: Command,
        cx: &Context<Self>,
    ) -> Task<anyhow::Result<String>> {
        let daemon = self.daemon.client();
        cx.background_executor().spawn(async move {
            match daemon.request(Uuid::nil(), Uuid::nil(), command)? {
                ResponsePayload::ProviderVersion { version } => Ok(version),
                _ => bail!("invalid provider version response"),
            }
        })
    }
}
