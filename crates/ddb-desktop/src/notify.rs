use crate::notification_format::{BODY_CHARS, TITLE_CHARS};
use std::{collections::HashMap, path::Path};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::Value,
};

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

fn markup(text: &str) -> String {
    text.chars()
        .take(BODY_CHARS)
        .fold(String::new(), |mut out, ch| {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '\0' => {}
                ch => out.push(ch),
            }
            out
        })
}

pub struct Notifications {
    connection: Connection,
    replaces: u32,
}

impl Notifications {
    pub fn new() -> zbus::Result<Self> {
        Ok(Self {
            connection: Connection::session()?,
            replaces: 0,
        })
    }

    /// Expected art paths are explicit local cover files from the artwork provider.
    pub fn now_playing(
        &mut self,
        title: &str,
        body: &str,
        artwork: Option<&Path>,
        timeout_ms: i32,
    ) -> zbus::Result<()> {
        let proxy = Proxy::new(&self.connection, DEST, PATH, DEST)?;
        let mut hints =
            HashMap::<&str, Value<'_>>::from([("desktop-entry", Value::from("deadbeef-rs"))]);
        if let Some(image) = artwork.and_then(Path::to_str) {
            hints.insert("image-path", Value::from(image));
        }
        let summary: String = title
            .chars()
            .filter(|c| *c != '\0')
            .take(TITLE_CHARS)
            .collect();
        self.replaces = proxy.call(
            "Notify",
            &(
                "DeaDBeeF",
                self.replaces,
                "deadbeef-rs",
                summary,
                markup(body),
                Vec::<&str>::new(),
                hints,
                timeout_ms,
            ),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn metadata_stays_text() {
        assert_eq!(super::markup("<B&>\0"), "&lt;B&amp;&gt;");
    }
    #[test]
    fn sends_replace_id_on_private_bus() {
        if std::env::var_os("DDB_TEST_DBUS").is_none() {
            return;
        }
        use std::sync::{Arc, Mutex};
        use zbus::zvariant::OwnedValue;
        let log = Arc::new(Mutex::new(Vec::new()));
        type Payload = (u32, String, String);
        struct Observer(Arc<Mutex<Vec<Payload>>>);
        #[zbus::interface(name = "org.freedesktop.Notifications")]
        impl Observer {
            #[allow(clippy::too_many_arguments)]
            fn notify(
                &self,
                app_name: &str,
                replaces_id: u32,
                app_icon: &str,
                summary: &str,
                body: &str,
                actions: Vec<String>,
                hints: HashMap<String, OwnedValue>,
                expire_timeout: i32,
            ) -> u32 {
                let _ = (app_name, app_icon, actions, hints, expire_timeout);
                self.0
                    .lock()
                    .unwrap()
                    .push((replaces_id, summary.into(), body.into()));
                42
            }
        }
        use super::*;
        let _service = zbus::blocking::connection::Builder::session()
            .unwrap()
            .name(DEST)
            .unwrap()
            .serve_at(PATH, Observer(log.clone()))
            .unwrap()
            .build()
            .unwrap();
        let mut client = Notifications::new().unwrap();
        client.now_playing("One", "A&B", None, 100).unwrap();
        let draft = crate::notification_format::Templates {
            title: "%title% • %artist%".into(),
            body: "A&B: %album%$crlf()%artist%".into(),
        };
        let text = draft.preview().unwrap();
        client
            .now_playing(&text.title, &text.body, None, 100)
            .unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                (0, "One".into(), "A&amp;B".into()),
                (
                    42,
                    "Sample Track • Sample Artist".into(),
                    "A&amp;B: Sample Album\nSample Artist".into()
                )
            ]
        );
    }
}
