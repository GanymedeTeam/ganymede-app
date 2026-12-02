use std::time::Duration;

use log::{error, info, warn};
use tauri::{AppHandle, Runtime};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

use crate::oauth::{self, Error};

const CALLBACK_PATH: &str = "/oauth/callback";
const LISTEN_TIMEOUT: Duration = Duration::from_secs(600);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const DONE_PAGE: &str = r#"<!doctype html>
<html>
  <head>
    <meta charset="utf-8">
    <title>Ganymède</title>
  </head>
  <body style="font-family: sans-serif; text-align: center; padding-top: 4rem;">
    <h1>Ganymède</h1>
    <p>Vous pouvez fermer cet onglet et retourner sur Ganymède.</p>
    <p>You can close this tab and go back to Ganymède.</p>
  </body>
</html>"#;

#[derive(Debug, PartialEq)]
enum Callback {
    Code(String),
    Denied(String),
    Ignored,
}

// Flatpak and Snap browsers hand custom schemes to the desktop portal, which may never
// launch the app, so the OAuth redirect is received on a loopback server (RFC 8252).
pub async fn listen<R: Runtime>(app: AppHandle<R>, state_id: String) -> Result<String, Error> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| Error::CallbackServer(e.to_string()))?;
    let port = listener
        .local_addr()
        .map_err(|e| Error::CallbackServer(e.to_string()))?
        .port();

    info!("[OAuth] Waiting for the OAuth callback on port {}", port);

    tauri::async_runtime::spawn(async move {
        match timeout(LISTEN_TIMEOUT, wait_for_callback(&listener, &state_id)).await {
            Ok(Callback::Code(code)) => {
                crate::window_manager::show_main_window(&app);

                if let Err(err) =
                    oauth::handle_oauth_callback_directly(&app, &code, &state_id).await
                {
                    error!("[OAuth] Failed to handle OAuth callback: {:?}", err);
                }
            }
            Ok(Callback::Denied(reason)) => {
                warn!("[OAuth] Authorization denied: {}", reason);
                oauth::cleanup_oauth_state_memory(&state_id);
            }
            Ok(Callback::Ignored) | Err(_) => {
                warn!("[OAuth] No OAuth callback received before timeout");
                oauth::cleanup_oauth_state_memory(&state_id);
            }
        }
    });

    Ok(format!("http://127.0.0.1:{}{}", port, CALLBACK_PATH))
}

async fn wait_for_callback(listener: &TcpListener, state_id: &str) -> Callback {
    loop {
        let mut stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(err) => {
                warn!("[OAuth] Failed to accept callback connection: {}", err);
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        let callback = read_callback(&mut stream, state_id).await;

        if callback != Callback::Ignored {
            return callback;
        }
    }
}

async fn read_callback(stream: &mut TcpStream, state_id: &str) -> Callback {
    let mut buffer = vec![0; 16 * 1024];

    let read = match timeout(READ_TIMEOUT, stream.read(&mut buffer)).await {
        Ok(Ok(read)) => read,
        _ => return Callback::Ignored,
    };

    let request = String::from_utf8_lossy(&buffer[..read]);
    let callback = request
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|line| line.split(' ').next())
        .map_or(Callback::Ignored, |target| parse_callback(target, state_id));

    let response = match callback {
        Callback::Ignored => {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }
        _ => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            DONE_PAGE.len(),
            DONE_PAGE
        ),
    };

    if let Err(err) = stream.write_all(response.as_bytes()).await {
        warn!("[OAuth] Failed to answer the browser: {}", err);
    }
    let _ = stream.shutdown().await;

    callback
}

fn parse_callback(target: &str, state_id: &str) -> Callback {
    let Some((CALLBACK_PATH, query)) = target.split_once('?') else {
        return Callback::Ignored;
    };

    let mut code = None;
    let mut state = None;
    let mut error = None;

    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        let Ok(value) = urlencoding::decode(&value.replace('+', " ")).map(|v| v.into_owned())
        else {
            continue;
        };

        match key {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }

    if state.as_deref() != Some(state_id) {
        return Callback::Ignored;
    }

    match (code, error) {
        (Some(code), _) => Callback::Code(code),
        (None, Some(error)) => Callback::Denied(error),
        (None, None) => Callback::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_code_with_matching_state() {
        assert_eq!(
            parse_callback("/oauth/callback?code=abc%2Fdef&state=s1", "s1"),
            Callback::Code("abc/def".to_string())
        );
    }

    #[test]
    fn parses_denied_authorization() {
        assert_eq!(
            parse_callback("/oauth/callback?error=access_denied&state=s1", "s1"),
            Callback::Denied("access_denied".to_string())
        );
    }

    #[test]
    fn ignores_other_state_or_path() {
        assert_eq!(
            parse_callback("/oauth/callback?code=abc&state=other", "s1"),
            Callback::Ignored
        );
        assert_eq!(parse_callback("/favicon.ico", "s1"), Callback::Ignored);
        assert_eq!(
            parse_callback("/other?code=abc&state=s1", "s1"),
            Callback::Ignored
        );
    }

    #[tokio::test]
    async fn answers_browser_and_returns_code() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let browser = tokio::spawn(async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream
                .write_all(
                    b"GET /oauth/callback?code=abc&state=s1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        });

        assert_eq!(
            wait_for_callback(&listener, "s1").await,
            Callback::Code("abc".to_string())
        );
        assert!(browser.await.unwrap().starts_with("HTTP/1.1 200 OK"));
    }
}
