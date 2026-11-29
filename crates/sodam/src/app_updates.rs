//! Update actions use background workers, never blocking GPUI render.

use super::{Root, UpdateState};
use gpui::prelude::*;
use gpui::Context;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

impl Root {
    pub(crate) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Installing
        ) {
            return;
        }
        self.update_state = UpdateState::Checking;
        self.update_progress.clear();
        cx.notify();
        let work = cx.background_spawn(async { crate::updater::check_latest() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.update_state = match result {
                    Ok(Some(release)) => UpdateState::Available(release),
                    Ok(None) => UpdateState::UpToDate,
                    Err(error) => UpdateState::Error(error.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn install_available_update(&mut self, cx: &mut Context<Self>) {
        let release = match &self.update_state {
            UpdateState::Available(release) => release.clone(),
            _ => return,
        };
        self.update_state = UpdateState::Installing;
        self.update_progress = self.tr("正在准备下载更新安装包…").to_string();
        cx.notify();

        let progress = Arc::new(Mutex::new(String::new()));
        let finished = Arc::new(AtomicBool::new(false));
        let progress_worker = progress.clone();
        let finished_worker = finished.clone();

        let work = cx.background_spawn(async move {
            let res = crate::updater::install_with_progress(&release, Some(progress_worker));
            finished_worker.store(true, Ordering::Release);
            res
        });

        let progress_poller = progress.clone();
        let finished_poller = finished.clone();
        cx.spawn(async move |this, cx| {
            while !finished_poller.load(Ordering::Acquire) {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let latest = progress_poller
                    .lock()
                    .ok()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if !latest.is_empty() {
                    let _ = this.update(cx, |root, cx| {
                        if root.update_progress != latest {
                            root.update_progress = latest;
                            cx.notify();
                        }
                    });
                }
            }
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.update_progress.clear();
                root.update_state = match result {
                    Ok(()) => UpdateState::Installed,
                    Err(error) => UpdateState::Error(error.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
    }
}
