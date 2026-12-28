use super::{RawWindowHandle, Selection, Sender, io};
use futures_lite::{StreamExt, future};
use std::{collections::HashMap, env, path::PathBuf, time::Duration};
use zbus::{
    Connection, Proxy,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

const DESKTOP: &str = "/org/freedesktop/portal/desktop";
type Response = (u32, HashMap<String, OwnedValue>);

pub(super) fn parent(handle: RawWindowHandle) -> io::Result<String> {
    match handle {
        RawWindowHandle::Xlib(w) => Ok(format!("x11:{:x}", w.window)),
        RawWindowHandle::Xcb(w) => Ok(format!("x11:{:x}", w.window.get())),
        // A Wayland surface pointer is not a portable parent identifier.
        RawWindowHandle::Wayland(_) => Ok(String::new()),
        _ => Err(io::Error::other("无法识别桌面窗口")),
    }
}

pub(super) fn choose(owner: String, tx: &Sender<Selection>) -> Selection {
    let dde = env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|s| s.eq_ignore_ascii_case("deepin") || s.eq_ignore_ascii_case("dde"));
    future::block_on(async {
        let bus = zbus::connection::Builder::session()
            .map_err(io::Error::other)?
            .method_timeout(Duration::from_secs(12))
            .build()
            .await
            .map_err(io::Error::other)?;
        if dde {
            let files = deepin(&bus, tx).await.map_err(io::Error::other)?;
            files
                .into_iter()
                .map(|s| {
                    let path = PathBuf::from(s);
                    path.is_absolute()
                        .then_some(path)
                        .ok_or_else(|| io::Error::other("请选择本地文件"))
                })
                .collect()
        } else {
            paths(portal(&bus, &owner, tx).await.map_err(io::Error::other)?)
        }
    })
}

// UOS's portal can turn multiple=true into a single-file request. Ask the
// desktop file manager for its native ExistingFiles dialog directly.
async fn deepin(bus: &Connection, tx: &Sender<Selection>) -> zbus::Result<Vec<String>> {
    const SERVICE: &str = "com.deepin.filemanager.filedialog";
    const EXISTING_FILES: i32 = 3;
    const ACCEPT_LABEL: i32 = 3;
    let manager = Proxy::new(
        bus,
        SERVICE,
        "/com/deepin/filemanager/filedialogmanager",
        "com.deepin.filemanager.filedialogmanager",
    )
    .await?;
    let path: OwnedObjectPath = manager.call("createDialog", &("",)).await?;
    let select = async {
        let dialog = Proxy::new(bus, SERVICE, &path, SERVICE).await?;
        let mut results = dialog.receive_signal("finished").await?;
        dialog.set_property("acceptMode", 0i32).await?;
        dialog
            .set_property("nameFilters", vec!["所有文件 (*)"])
            .await?;
        dialog
            .call_method("setFileMode", &(EXISTING_FILES,))
            .await?;
        dialog.call_method("setWindowTitle", &("发送文件",)).await?;
        dialog
            .call_method("setLabelText", &(ACCEPT_LABEL, "发送"))
            .await?;
        let interval: i32 = dialog.get_property("heartbeatInterval").await?;
        dialog.call_method("show", &()).await?;
        dialog.call_method("activateWindow", &()).await?;
        let heartbeat = async {
            loop {
                async_io::Timer::after(Duration::from_millis((interval.max(1000) / 2) as u64))
                    .await;
                dialog.call_method("makeHeartbeat", &()).await?;
            }
        };
        let finished = async {
            let msg = results
                .next()
                .await
                .ok_or_else(|| zbus::Error::Failure("系统文件选择器已退出".into()))?;
            match msg.body().deserialize::<i32>()? {
                0 => Ok(Vec::new()),
                1 => dialog.call("selectedFiles", &()).await,
                _ => Err(zbus::Error::Failure("无效的文件选择结果".into())),
            }
        };
        future::or(finished, heartbeat).await
    };
    let cancelled = async {
        tx.closed().await;
        Ok(Vec::new())
    };
    let result = future::or(cancelled, select).await;
    manager.call_method("destroyDialog", &(path,)).await?;
    result
}

async fn portal(bus: &Connection, owner: &str, tx: &Sender<Selection>) -> zbus::Result<Response> {
    let sender = bus
        .unique_name()
        .ok_or(zbus::Error::MissingField)?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let token = format!("tautog_{}", rand::random::<u64>());
    let path = ObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))?;
    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    let dialog = Proxy::new(bus, SERVICE, DESKTOP, "org.freedesktop.portal.FileChooser").await?;
    let handle = Proxy::new(bus, SERVICE, path.clone(), "org.freedesktop.portal.Request").await?;
    let select = async {
        let options = HashMap::from([
            ("multiple", Value::from(true)),
            ("modal", Value::from(true)),
            ("accept_label", Value::from("发送")),
            ("handle_token", Value::from(token.as_str())),
        ]);
        // Subscribe before OpenFile so even an immediate cancellation arrives.
        let mut responses = handle.receive_signal("Response").await?;
        let mut changes = dialog.receive_owner_changed().await?;
        let actual: OwnedObjectPath = dialog
            .call("OpenFile", &(owner, "发送文件", options))
            .await?;
        if actual.as_str() != path.as_str() {
            return Err(zbus::Error::Failure(
                "系统返回了错误的文件选择请求编号".into(),
            ));
        }
        let lost_service = async {
            while let Some(Some(_)) = changes.next().await {}
            None
        };
        let response = future::or(responses.next(), lost_service)
            .await
            .ok_or_else(|| zbus::Error::Failure("系统文件选择服务已退出".into()))?;
        response.body().deserialize()
    };
    let cancel = async {
        tx.closed().await;
        handle.call_noreply("Close", &()).await?;
        Ok((1, HashMap::new()))
    };
    future::or(cancel, select).await
}

fn paths((status, mut fields): Response) -> Selection {
    match status {
        // The portal can report Escape/window close as "interaction ended"
        // (2) and the cancel button as "cancelled" (1). Neither selects files.
        1 | 2 => return Ok(Vec::new()),
        0 => (),
        _ => return Err(io::Error::other("系统文件选择器返回错误")),
    }
    let uris = fields
        .remove("uris")
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| io::Error::other("系统未返回所选文件"))?;
    uris.into_iter()
        .map(|uri| {
            url::Url::parse(&uri)
                .ok()
                .filter(|u| u.scheme() == "file" && u.query().is_none() && u.fragment().is_none())
                .and_then(|u| u.to_file_path().ok())
                .ok_or_else(|| io::Error::other("请选择本地文件"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(uris: Vec<&str>) -> Selection {
        let value = OwnedValue::try_from(Value::from(uris)).unwrap();
        paths((0, HashMap::from([("uris".to_owned(), value)])))
    }

    #[test]
    fn portal_preserves_selection_order_and_escaped_names() {
        let files = selected(vec![
            "file:///tmp/%E4%B8%AD%E6%96%87%20%23%25%3F.txt",
            "file:///tmp/A+B%20C.png",
        ])
        .unwrap();
        assert_eq!(files[0].to_str(), Some("/tmp/中文 #%?.txt"));
        assert_eq!(files[1].to_str(), Some("/tmp/A+B C.png"));
        assert!(paths((1, HashMap::new())).unwrap().is_empty());
        assert!(paths((2, HashMap::new())).unwrap().is_empty());
        assert!(paths((3, HashMap::new())).is_err());
        assert!(paths((0, HashMap::new())).is_err());
        assert!(selected(vec!["file:///tmp/good", "https://example.org/file"]).is_err());
        assert!(selected(vec!["file://another-host/file"]).is_err());
    }
}
