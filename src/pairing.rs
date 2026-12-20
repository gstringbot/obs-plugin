//! Single-use ticket exchange. OBS saves only a spent ticket as a vault
//! reference. Never send the stored bearer to a changed endpoint.
use crate::config::ConnectionConfig;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig,
};
use windows_sys::Win32::Security::Credentials::*;

#[derive(Serialize, Deserialize)]
pub struct Account {
    pub token: String,
    pub display: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    endpoint: String,
}
fn target(conn: &ConnectionConfig) -> Option<Vec<u16>> {
    let id = conn.token.strip_prefix("pair.")?;
    if id.len() != 48 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        format!("GStringCaptions/{id}")
            .encode_utf16()
            .chain([0])
            .collect(),
    )
}

pub fn load(conn: &ConnectionConfig) -> Option<Account> {
    let name = target(conn)?;
    let mut ptr = std::ptr::null_mut();
    // SAFETY: name is NUL terminated. CredRead owns its output until CredFree.
    let result = unsafe {
        if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 || ptr.is_null() {
            return None;
        }
        let data = &*ptr;
        let account = if data.CredentialBlob.is_null() {
            None
        } else {
            let slice =
                std::slice::from_raw_parts(data.CredentialBlob, data.CredentialBlobSize as usize);
            serde_json::from_slice::<Account>(slice).ok()
        };
        CredFree(ptr.cast());
        account
    };
    result.filter(|a| a.endpoint == conn.ws_url)
}

async fn exchange(conn: &ConnectionConfig) -> Option<Account> {
    let url = format!("{}/pair", conn.ws_url.strip_suffix("/ws")?);
    let mut request = url.into_client_request().ok()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", conn.token)).ok()?,
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(8192))
        .max_frame_size(Some(8192));
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(request, Some(config), true)
        .await
        .ok()?;
    let mut account: Account = serde_json::from_str(ws.next().await?.ok()?.to_text().ok()?).ok()?;
    account.endpoint = conn.ws_url.clone();
    let display = url::Url::parse(&account.display).ok()?;
    let valid_screen = display.query_pairs().any(|(key, value)| {
        key == "screen" && value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit())
    });
    if !account.token.starts_with("v1.")
        || HeaderValue::from_str(&account.token).is_err()
        || display.scheme() != "https"
        || !valid_screen
        || !display
            .query_pairs()
            .any(|(key, value)| key == "token" && value.starts_with("v1."))
        || !display.path().starts_with("/overlay/display/")
        || !(320..=3840).contains(&account.width)
        || !(240..=2160).contains(&account.height)
    {
        return None;
    }
    Some(account)
}

pub async fn redeem(conn: &ConnectionConfig) -> Result<(), &'static str> {
    let mut name = target(conn).ok_or("Invalid pairing code.")?;
    let account = tokio::time::timeout(std::time::Duration::from_secs(6), exchange(conn))
        .await
        .ok()
        .flatten()
        .ok_or("Pairing failed. Copy a fresh code and retry within two minutes.")?;
    let mut blob = serde_json::to_vec(&account).map_err(|_| "Could not save account.")?;
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: name.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: both buffers live until the synchronous write returns.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(
            "Could not store account in Windows Credential Manager. Use a new code or manual key.",
        );
    }
    Ok(())
}

/// Called synchronously from the explicit OBS properties button on the UI thread.
pub fn add_display(account: &Account) -> Result<(), &'static str> {
    let obs = crate::obs_abi::api().ok_or("OBS unavailable.")?;
    let frontend = obs.frontend.as_ref().ok_or("OBS frontend unavailable.")?;
    let api = &obs.scenes;
    let name = c"GString Captions Display";
    let url =
        std::ffi::CString::new(account.display.as_bytes()).map_err(|_| "Invalid display URL.")?;
    // SAFETY: OBS owns the scene. We hold strong references to both sources
    // until the scene has taken its own reference, and release them on failure.
    unsafe {
        let existing = (api.find)(name.as_ptr());
        if !existing.is_null() {
            (api.release)(existing);
            return Err("GString Captions Display exists. Reuse it or update its URL in OBS.");
        }
        let scene_source = (frontend.current_scene)();
        if scene_source.is_null() {
            return Err("Select a scene first.");
        }
        let scene = (api.scene)(scene_source);
        let settings = (api.new_data)();
        let mut added = false;
        if !settings.is_null() {
            if !scene.is_null() {
                (api.set_string)(settings, c"url".as_ptr(), url.as_ptr());
                (api.set_int)(settings, c"width".as_ptr(), i64::from(account.width));
                (api.set_int)(settings, c"height".as_ptr(), i64::from(account.height));
                let source = (api.create)(
                    c"browser_source".as_ptr(),
                    name.as_ptr(),
                    settings,
                    std::ptr::null_mut(),
                );
                if !source.is_null() {
                    added = !(api.add)(scene, source).is_null();
                    (api.release)(source);
                }
            }
            (api.free_data)(settings);
        }
        (api.release)(scene_source);
        if added {
            Ok(())
        } else {
            Err("Could not add a browser source. Check the OBS browser plugin.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
        },
    };

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn pairs_over_a_separate_socket_without_writing_to_the_user_vault() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let conn = ConnectionConfig {
            guest: false,
            ws_url: format!("ws://{}/overlay/ws", listener.local_addr().unwrap()),
            token: format!("pair.{}", "1".repeat(48)),
        };
        assert!(target(&conn).is_some());
        let header = format!("Bearer {}", conn.token);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(stream, |req: &Request, res: Response| {
                assert_eq!(req.uri().to_string(), "/overlay/pair");
                assert_eq!(req.headers()["authorization"], header);
                Ok(res)
            })
            .await
            .unwrap();
            let payload = serde_json::json!({
                "token":"v1.capture.test",
                "display":"https://example.test/overlay/display/42?token=v1.display.test&screen=0123456789abcdef",
                "width":1920, "height":1080
            });
            socket
                .send(Message::Text(payload.to_string().into()))
                .await
                .unwrap();
        });
        let account = exchange(&conn).await.unwrap();
        server.await.unwrap();
        assert_eq!(account.token, "v1.capture.test");
        assert_eq!(account.endpoint, conn.ws_url);
    }
}
