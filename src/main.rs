mod bookmarks;
mod config;
mod history;
mod search;

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use config::BrowserConfig;

const ROFI_THEME: &str = "window { fullscreen: true; } mainbox { padding: 2%; }";

#[derive(Debug, Clone)]
struct Tab {
    target_id: String,
    title: String,
    url: String,
    port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = BrowserConfig::from_env();
    let tabs = get_tabs(&config).await?;
    
    let menu = build_menu(&tabs, &config);
    let selection = show_rofi_menu(&menu, &config)?;
    
    if !selection.is_empty() {
        handle_selection(selection, tabs, &config).await?;
    }

    Ok(())
}

/* ───────────────────────────────────────────── */
/* CDP                                          */
/* ───────────────────────────────────────────── */

async fn get_tabs(config: &BrowserConfig) -> Result<Vec<Tab>> {
    let mut tabs = get_tabs_on_port(config.cdp_port)?;
    // Other profiles (e.g. web apps) are optional — skip ports nothing listens on.
    for port in config.cdp_ports().into_iter().skip(1) {
        if let Ok(more) = get_tabs_on_port(port) {
            tabs.extend(more);
        }
    }
    Ok(tabs)
}

fn get_tabs_on_port(port: u16) -> Result<Vec<Tab>> {
    let cdp_url = format!("http://localhost:{}/json", port);
    let targets: serde_json::Value = reqwest_blocking(&cdp_url)?;
    let tabs = targets
        .as_array()
        .ok_or_else(|| anyhow!("Expected array from /json"))?
        .iter()
        .filter(|t| {
            t["type"] == "page"
                && !t["url"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("chrome-extension://")
        })
        .map(|t| Tab {
            target_id: t["id"].as_str().unwrap_or("").to_string(),
            title: t["title"].as_str().unwrap_or("Untitled").to_string(),
            url: t["url"].as_str().unwrap_or("").to_string(),
            port,
        })
        .collect();
    Ok(tabs)
}

/* ───────────────────────────────────────────── */
/* Rofi Menu                                    */
/* ───────────────────────────────────────────── */

fn build_menu(tabs: &[Tab], config: &BrowserConfig) -> String {
    let mut menu = String::new();
    menu.push_str(&format!("Tabs: {}\n", tabs.len()));
    menu.push_str("────\n");
    menu.push_str(&format!("Search ({})\n", config.name));
    menu.push_str("────\n");

    for (i, tab) in tabs.iter().enumerate() {
        menu.push_str(&format!("{}. {} - {}\n", i + 1, tab.title, tab.url));
    }

    menu.push_str("────\n");
    menu.push_str("- Bookmarks\n");
    menu.push_str("- Bookmarks incognito\n");
    menu.push_str("- New Tab\n");
    menu.push_str("- Close Tab\n");
    menu.push_str("- Close ALL Tabs\n");
    menu.push_str("- Close ALL Tabs and Save\n");
    menu.push_str("- Close incognito Tabs and Save\n");
    menu.push_str("- Search in incognito\n");
    menu.push_str("- History\n");
    menu.push_str("- Save Tabs\n");
    menu.push_str("- Saved Tabs\n");
    menu.push_str("- Saved Tabs incognito\n");
    menu.push_str("- Exit\n");
    
    menu
}

fn show_rofi_menu(menu: &str, config: &BrowserConfig) -> Result<String> {
    let mut child = Command::new("rofi")
        .args([
            "-dmenu",
            "-i",
            "-p",
            &format!("{} Tabs", config.name),
            "-theme-str",
            ROFI_THEME,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(menu.as_bytes())?;
        stdin.flush()?;
        drop(stdin);
    }
    
    let output = child.wait_with_output()?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/* ───────────────────────────────────────────── */
/* Actions                                      */
/* ───────────────────────────────────────────── */

async fn handle_selection(sel: String, tabs: Vec<Tab>, config: &BrowserConfig) -> Result<()> {
    if sel.starts_with("Search (") {
        search::regular::run(config).await?;
    } else if sel == "- Bookmarks" {
        tokio::task::spawn_blocking({
            let cfg = config.clone();
            move || bookmarks::show_bookmarks(false, &cfg)
        })
        .await??;
    } else if sel == "- Bookmarks incognito" {
        tokio::task::spawn_blocking({
            let cfg = config.clone();
            move || bookmarks::show_bookmarks(true, &cfg)
        })
        .await??;
    } else if sel == "- History" {
        tokio::task::spawn_blocking({
            let cfg = config.clone();
            move || history::show_history(&cfg)
        })
        .await??;
    } else if sel == "- Search in incognito" {
        search::incognito::run(config).await?;
    } else if sel == "- New Tab" {
        open_tab("about:blank", config).await?;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        config.run_post_switch_hook(config.cdp_port, None)?;
    } else if sel == "- Close Tab" {
        let tab_options: Vec<String> = tabs.iter()
            .enumerate()
            .map(|(i, t)| format!("{}. {} - {}", i + 1, t.title, t.url))
            .collect();
        let options = tab_options.join("\n");
        let chosen = rofi_multi_select("Close tabs", &options);
        for line in chosen.lines() {
            if let Some(idx_str) = line.split('.').next() {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    let idx = idx.saturating_sub(1);
                    if let Some(tab) = tabs.get(idx) {
                        let _ = close_tab(tab).await;
                    }
                }
            }
        }
    } else if sel == "- Close ALL Tabs" {
        if rofi_confirm("Close ALL tabs?") == "YES" {
            close_all_tabs(config).await?;
        }
    } else if sel == "- Close ALL Tabs and Save" {
        if rofi_confirm("Close ALL tabs and save them?") == "YES" {
            save_tabs(config, false).await?;
            close_all_tabs(config).await?;
        }
    } else if sel == "- Close incognito Tabs and Save" {
        if rofi_confirm("Close incognito tabs and save them?") == "YES" {
            save_tabs(config, true).await?;
            close_incognito_tabs(config).await?;
        }
    } else if sel == "- Save Tabs" {
        save_tabs(config, false).await?;
    } else if sel == "- Saved Tabs" {
        show_saved_tabs(config, false).await?;
    } else if sel == "- Saved Tabs incognito" {
        show_saved_tabs(config, true).await?;
    } else if sel == "- Exit" {
        std::process::exit(0);
    } else if sel.chars().next().map_or(false, |c| c.is_numeric()) {
        let idx: usize = sel
            .split('.')
            .next()
            .ok_or_else(|| anyhow!("Failed to parse selection"))?
            .parse::<usize>()?;
        let idx = idx.saturating_sub(1);
        if let Some(tab) = tabs.get(idx) {
            activate_tab(tab).await?;
            config.run_post_switch_hook(tab.port, Some(&tab.title))?;
        }
    }

    Ok(())
}

/* ───────────────────────────────────────────── */
/* Helpers                                      */
/* ───────────────────────────────────────────── */

fn rofi_confirm(prompt: &str) -> String {
    let mut child = Command::new("rofi")
        .args(["-dmenu", "-p", prompt])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"NO\nYES\n");
        let _ = stdin.flush();
    }
    
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn rofi_multi_select(prompt: &str, options: &str) -> String {
    let mut child = Command::new("rofi")
        .args([
            "-dmenu",
            "-multi-select",
            "-p",
            prompt,
            "-theme-str",
            ROFI_THEME,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(options.as_bytes());
        let _ = stdin.flush();
    }
    
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

async fn open_tab(url: &str, config: &BrowserConfig) -> Result<()> {
    cdp_simple("Target.createTarget", json!({ "url": url }), config.cdp_port).await
}

async fn close_tab(tab: &Tab) -> Result<()> {
    cdp_simple("Target.closeTarget", json!({ "targetId": tab.target_id }), tab.port).await
}

async fn close_all_tabs(config: &BrowserConfig) -> Result<()> {
    for tab in get_tabs(config).await? {
        let _ = close_tab(&tab).await;
    }
    Ok(())
}

async fn close_incognito_tabs(config: &BrowserConfig) -> Result<()> {
    let mut groups = vec![(config.cdp_port, get_all_targets(config.cdp_port).await?)];
    for port in config.cdp_ports().into_iter().skip(1) {
        if let Ok(group) = get_all_targets(port).await {
            groups.push((port, group));
        }
    }
    for (port, (default_context, targets)) in groups {
        for target in targets.into_iter().filter(|t| {
            t["type"] == "page"
                && !t["url"].as_str().unwrap_or("").starts_with("chrome-extension://")
                && is_incognito(t, default_context.as_deref())
        }) {
            if let Some(id) = target["targetId"].as_str() {
                let _ = cdp_simple("Target.closeTarget", json!({ "targetId": id }), port).await;
            }
        }
    }
    Ok(())
}

async fn activate_tab(tab: &Tab) -> Result<()> {
    cdp_simple("Target.activateTarget", json!({ "targetId": tab.target_id }), tab.port).await
}

/// Appends page targets to separate regular and incognito files for today.
async fn save_tabs(config: &BrowserConfig, incognito_only: bool) -> Result<()> {
    let mut groups = vec![get_all_targets(config.cdp_port).await?];
    // Other profiles are optional, as with get_tabs.
    for port in config.cdp_ports().into_iter().skip(1) {
        if let Ok(group) = get_all_targets(port).await {
            groups.push(group);
        }
    }

    let stamp = date_stamp()?;
    let day = &stamp[..10];
    let dir = saved_tabs_dir()?;
    fs::create_dir_all(&dir)?;
    for (default_context, targets) in groups {
        let (private, regular): (Vec<_>, Vec<_>) = targets
            .into_iter()
            .partition(|t| is_incognito(t, default_context.as_deref()));
        if !incognito_only {
            append_snapshot(
                &dir.join(format!("brave-tabs-{}.txt", day)),
                &target_lines(&regular),
                &stamp,
            )?;
        }
        append_snapshot(
            &dir.join(format!("brave-tabs-{}-incognito.txt", day)),
            &target_lines(&private),
            &stamp,
        )?;
    }
    Ok(())
}

fn append_snapshot(path: &Path, lines: &[String], stamp: &str) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut content = format!("# saved {}\n", stamp);
    content.push_str(&lines.join("\n"));
    content.push('\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(content.as_bytes())?;
    Ok(())
}

fn saved_tabs_dir() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .ok_or_else(|| anyhow!("No data directory"))?
        .join("brave-rofi/tabs"))
}

/// Lists snapshots newest-first, then reopens the selected tabs (optionally incognito).
async fn show_saved_tabs(config: &BrowserConfig, incognito: bool) -> Result<()> {
    let dir = saved_tabs_dir()?;
    let mut files: Vec<String> = fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_saved_file(name, incognito))
        .collect();
    if files.is_empty() {
        return Err(anyhow!("No saved {} tabs in {}", mode_label(incognito), dir.display()));
    }
    files.sort_by(|a, b| b.cmp(a));

    let prompt = if incognito {
        "Saved tabs (incognito)"
    } else {
        "Saved tabs"
    };
    let chosen_file = rofi_multi_select(prompt, &files.join("\n"));
    let name = chosen_file.lines().next().unwrap_or("");
    if name.is_empty() {
        return Ok(());
    }

    let content = fs::read_to_string(dir.join(name))?;
    let tabs: Vec<&str> = content.lines().filter(|line| tab_url(line).is_some()).collect();
    if tabs.is_empty() {
        return Ok(());
    }
    let menu = format!("- Open ALL\n{}", tabs.join("\n"));
    let chosen_tabs = rofi_multi_select("Open tabs", &menu);
    let urls = selected_urls(&tabs, &chosen_tabs);
    if urls.is_empty() {
        return Ok(());
    }
    if incognito {
        // One launch with all URLs keeps them in a single private window.
        Command::new(&config.executable)
            .arg("--incognito")
            .args(&urls)
            .spawn()?;
        config.run_post_switch_hook(config.cdp_port, None)?;
    } else {
        for url in urls {
            open_tab(url, config).await?;
        }
    }
    Ok(())
}

fn is_saved_file(name: &str, incognito: bool) -> bool {
    name.starts_with("brave-tabs-")
        && name.ends_with(".txt")
        && name.ends_with("-incognito.txt") == incognito
}

fn mode_label(incognito: bool) -> &'static str {
    if incognito {
        "incognito"
    } else {
        "regular"
    }
}

fn is_incognito(target: &serde_json::Value, default_context: Option<&str>) -> bool {
    match target["browserContextId"].as_str() {
        Some(id) => Some(id) != default_context,
        None => false,
    }
}

fn selected_urls<'a>(tabs: &'a [&'a str], chosen: &'a str) -> Vec<&'a str> {
    if chosen.lines().any(|line| line == "- Open ALL") {
        tabs.iter().filter_map(|line| tab_url(line)).collect()
    } else {
        chosen.lines().filter_map(tab_url).collect()
    }
}

fn tab_url(line: &str) -> Option<&str> {
    line.split_once('\t')
        .map(|(_, url)| url)
        .filter(|url| !url.is_empty())
}

/// Zero-padded so filenames sort chronologically.
fn date_stamp() -> Result<String> {
    let out = Command::new("date").arg("+%Y-%m-%d_%H-%M-%S").output()?;
    if !out.status.success() {
        return Err(anyhow!("date failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn target_lines(targets: &[serde_json::Value]) -> Vec<String> {
    targets
        .iter()
        .filter(|t| t["type"] == "page")
        .filter(|t| {
            !t["url"]
                .as_str()
                .unwrap_or("")
                .starts_with("chrome-extension://")
        })
        .map(|t| {
            format!(
                "{}\t{}",
                t["title"].as_str().unwrap_or("Untitled"),
                t["url"].as_str().unwrap_or("")
            )
        })
        .collect()
}

async fn get_all_targets(port: u16) -> Result<(Option<String>, Vec<serde_json::Value>)> {
    let cdp_url = format!("http://localhost:{}/json/version", port);
    let version: serde_json::Value = reqwest_blocking(&cdp_url)?;
    let ws_url = version["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| anyhow!("No debugger URL"))?;
    let (mut ws, _) = connect_async(Url::parse(ws_url)?).await?;
    ws.send(Message::Text(
        json!({ "id": 1, "method": "Target.getBrowserContexts" }).to_string(),
    ))
    .await?;
    ws.send(Message::Text(
        json!({ "id": 2, "method": "Target.getTargets" }).to_string(),
    ))
    .await?;

    let mut default_context = None;
    let mut targets = Vec::new();
    let mut received = 0;
    while let Some(message) = ws.next().await {
        if let Message::Text(text) = message? {
            let response: serde_json::Value = serde_json::from_str(&text)?;
            match response["id"].as_i64() {
                Some(1) => {
                    default_context = response["result"]["defaultBrowserContextId"]
                        .as_str()
                        .map(str::to_string);
                    received += 1;
                }
                Some(2) => {
                    targets = response["result"]["targetInfos"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    received += 1;
                }
                _ => {}
            }
            if received == 2 {
                break;
            }
        }
    }
    if received < 2 {
        return Err(anyhow!("Incomplete CDP target response on port {}", port));
    }
    Ok((default_context, targets))
}

async fn cdp_simple(method: &str, params: serde_json::Value, port: u16) -> Result<()> {
    let cdp_url = format!("http://localhost:{}/json/version", port);
    let version: serde_json::Value = reqwest_blocking(&cdp_url)?;
    let ws_url = version["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| anyhow!("No debugger URL"))?;
    let (mut ws, _) = connect_async(Url::parse(ws_url)?).await?;
    let msg = json!({ "id": 1, "method": method, "params": params });
    ws.send(Message::Text(msg.to_string())).await?;
    Ok(())
}

fn reqwest_blocking(url: &str) -> Result<serde_json::Value> {
    let out = Command::new("curl").arg("-s").arg(url).output()?;
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::{
        build_menu, date_stamp, is_incognito, is_saved_file, selected_urls, tab_url, target_lines,
    };
    use crate::config::BrowserConfig;
    use serde_json::json;

    #[test]
    fn save_lines_include_incognito_and_skip_extensions() {
        let targets = vec![
            json!({"type": "page", "title": "Normal", "url": "https://example.com"}),
            json!({"type": "page", "title": "Incognito", "url": "https://secret.example", "browserContextId": "ABC"}),
            json!({"type": "page", "title": "Extension", "url": "chrome-extension://abc/foo"}),
            json!({"type": "utility", "title": "Network", "url": ""}),
        ];

        assert_eq!(
            target_lines(&targets),
            vec![
                "Normal\thttps://example.com",
                "Incognito\thttps://secret.example",
            ]
        );
    }

    #[test]
    fn open_all_expands_to_every_tab() {
        let tabs = ["A\thttps://a.example", "B\thttps://b.example"];
        assert_eq!(
            selected_urls(&tabs, "- Open ALL\nB\thttps://b.example"),
            vec!["https://a.example", "https://b.example"]
        );
        assert_eq!(
            selected_urls(&tabs, "B\thttps://b.example"),
            vec!["https://b.example"]
        );
    }

    #[test]
    fn saved_files_are_split_by_mode() {
        assert!(is_saved_file("brave-tabs-2026-11-28.txt", false));
        assert!(!is_saved_file("brave-tabs-2026-11-28.txt", true));
        assert!(is_saved_file("brave-tabs-2026-11-28-incognito.txt", true));
        assert!(!is_saved_file("brave-tabs-2026-11-28-incognito.txt", false));
    }

    #[test]
    fn incognito_targets_are_detected_by_context() {
        let default = Some("default-id");
        assert!(!is_incognito(&json!({"type": "page"}), default));
        assert!(!is_incognito(&json!({"browserContextId": "default-id"}), default));
        assert!(is_incognito(&json!({"browserContextId": "private-id"}), default));
    }

    #[test]
    fn menu_offers_close_all_and_save() {
        let config = BrowserConfig {
            name: "Test".to_string(),
            executable: "brave".to_string(),
            history_path: String::new(),
            cdp_port: 9222,
            extra_cdp_ports: Vec::new(),
            post_switch_hook: None,
        };
        assert!(build_menu(&[], &config).contains("- Close ALL Tabs and Save"));
        assert!(build_menu(&[], &config).contains("- Close incognito Tabs and Save"));
    }

    #[test]
    fn tab_url_skips_headers_and_empty_lines() {
        assert_eq!(
            tab_url("Some title\thttps://example.com"),
            Some("https://example.com")
        );
        assert_eq!(tab_url("# saved 2026-11-28_07-52-06"), None);
        assert_eq!(tab_url("Title\t"), None);
    }

    #[test]
    fn date_stamp_is_lexically_sortable() {
        let stamp = date_stamp().unwrap();
        assert_eq!(stamp.len(), 19);
        assert_eq!(stamp.chars().filter(|c| c.is_ascii_digit()).count(), 14);
    }
}
