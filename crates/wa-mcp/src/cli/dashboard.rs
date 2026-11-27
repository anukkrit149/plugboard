//! `plugboard dashboard`: serves the local page until Ctrl-C.

use super::install::Runner;
use crate::dashboard::Dashboard;
use wa_ipc::{IpcClient, Role};
use wa_store::Paths;

/// Opens `url` in the default browser unless `open` is false. Returns whether
/// a browser was asked to open it.
pub fn open_browser(runner: &dyn Runner, url: &str, open: bool) -> bool {
    open && runner
        .run("open", &[url.to_owned()], None)
        .is_ok_and(|output| output.success)
}

pub async fn run(runner: &dyn Runner, paths: &Paths, open: bool) -> anyhow::Result<()> {
    if IpcClient::connect(&paths.socket, Role::Cli).await.is_err() {
        println!("The Plugboard daemon isn't running. Start it with `plugboard install`.");
    }
    let dashboard = Dashboard::bind(paths.socket.clone()).await?;
    let url = dashboard.login_url();
    println!(
        "Dashboard running at http://{} (this Mac only).",
        dashboard.addr()
    );
    if open_browser(runner, &url, open) {
        println!("Opened it in your browser.");
    } else {
        println!("Open this link in your browser. It works once:\n  {url}");
    }
    println!("Press Ctrl-C to stop.");
    dashboard
        .serve(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    println!("Dashboard stopped.");
    Ok(())
}
