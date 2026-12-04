use tauri::{App, Runtime, Url, WebviewWindowBuilder, webview::NewWindowResponse};

fn allows_document(url: &Url, https: bool, development: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let scheme = if https { "https" } else { "http" };
    (url.scheme() == scheme && url.host_str() == Some("tauri.localhost") && url.port().is_none())
        || (development && url.scheme() == "http" && url.host_str() == Some("localhost") && url.port() == Some(1420))
}

pub fn create_main_window<R: Runtime>(app: &App<R>) -> tauri::Result<()> {
    let window = app.config().app.windows.iter().find(|config| config.label == "main")
        .expect("Atlas requires a configured main window");
    let https = window.use_https_scheme;
    WebviewWindowBuilder::from_config(app, window)?
        .on_navigation(move |url| allows_document(url, https, cfg!(debug_assertions) && tauri::is_dev()))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn main_window_accepts_only_its_bundled_origin_in_release() {
        let check = |url: &str, https, dev| allows_document(&Url::parse(url).unwrap(), https, dev);
        assert!(check("http://tauri.localhost/index.html#/rules", false, false));
        assert!(check("https://tauri.localhost/", true, false));
        assert!(check("http://localhost:1420", false, true));
        for url in ["http://localhost:1420", "http://127.0.0.1:17943", "https://example.com/",
            "http://tauri.localhost.example.com", "http://user@tauri.localhost/", "http://tauri.localhost:8080",
            "file:///C:/test.html", "data:text/plain,Atlas", "https://tauri.localhost"] {
            assert!(!check(url, false, false), "{url}");
        }
    }
}
