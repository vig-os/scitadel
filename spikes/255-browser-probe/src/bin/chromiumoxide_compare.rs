//! Same escapes as the pipe probe, through upstream chromiumoxide 0.9.1 with
//! its own request interception (`enable_request_intercept`).
//! usage: cox <chrome> <profile> <publisher-origin> <evil-origin> <hits>
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EventRequestPaused, FailRequestParams,
};
use chromiumoxide::cdp::browser_protocol::network::ErrorReason;
use futures::StreamExt;
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let (chrome, profile, pubo, evil, hits) = (&a[1], &a[2], &a[3], &a[4], &a[5]);
    let cfg = BrowserConfig::builder()
        .chrome_executable(chrome)
        .user_data_dir(profile)
        .enable_request_intercept()
        .build()
        .map_err(anyhow::Error::msg)?;
    let (browser, mut handler) = Browser::launch(cfg).await?;
    tokio::spawn(async move { while let Some(_) = handler.next().await {} });
    println!("chromiumoxide transport: {}", browser.websocket_address());
    let page = browser.new_page("about:blank").await?;
    let mut paused = page.event_listener::<EventRequestPaused>().await?;
    let p2 = page.clone();
    let allow = pubo.clone();
    tokio::spawn(async move {
        while let Some(ev) = paused.next().await {
            let ok = ev.request.url.starts_with(&allow) || ev.request.url.starts_with("data:");
            if ok {
                let _ = p2
                    .execute(ContinueRequestParams::new(ev.request_id.clone()))
                    .await;
            } else {
                let _ = p2
                    .execute(FailRequestParams::new(
                        ev.request_id.clone(),
                        ErrorReason::BlockedByClient,
                    ))
                    .await;
            }
        }
    });
    std::fs::write(hits, "")?;
    page.goto(format!("{pubo}/redirect-evil")).await.ok();
    page.goto(format!("{pubo}/article")).await.ok();
    let _ = page
        .evaluate(format!("window.open('{evil}/popup'); 1"))
        .await;
    let _ = page.evaluate(format!("(()=>{{const a=document.createElement('a');a.href='{evil}/blank';a.target='_blank';document.body.append(a);a.click();return 1}})()")).await;
    page.goto(format!("{pubo}/sw.html")).await.ok();
    tokio::time::sleep(Duration::from_secs(2)).await;
    page.goto(format!("{pubo}/sw.html")).await.ok();
    let _ = page.evaluate("fetch('/sw/evil').then(()=>1,()=>0)").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let reached = std::fs::read_to_string(hits)?;
    println!(
        "[{}] chromiumoxide: evil hits={:?}",
        if reached.trim().is_empty() {
            "PASS"
        } else {
            "FAIL"
        },
        reached.lines().collect::<Vec<_>>()
    );
    Ok(())
}
