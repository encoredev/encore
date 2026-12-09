//! `encore dashboard`: opens the dev dashboard on the app around the working
//! directory. Nothing is started: the dashboard shows what the app has done
//! and lets you start it from there.

use anyhow::bail;
use console::style;
use encore_daemon_api as v3;

use crate::{daemon_api, find_app_root, runtime, said, workspace};

pub fn run() -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let tracked = api
            .apps
            .track(v3::TrackAppRequest {
                workspace: workspace(&root, None),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .into_owned();
        let url = tracked.dashboard_url;
        if url.is_empty() {
            bail!("the Encore daemon is not serving a dev dashboard");
        }
        match crate::browser::open(&url) {
            true => println!("Opened dev dashboard: {}", style(&url).underlined()),
            false => println!("Dev dashboard: {}", style(&url).underlined()),
        }
        Ok(())
    })
}
