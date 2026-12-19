//! One bounded WebSocket exchange per queued body. No per-seat idle task.
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

type Socket = WebSocketStream<UnixStream>;

async fn send(ws: &mut Socket, value: Value) -> Result<(), String> {
    ws.send(Message::text(value.to_string()))
        .await
        .map_err(|e| e.to_string())
}

async fn call(ws: &mut Socket, id: u32, method: &str, params: Value) -> Result<Value, String> {
    send(ws, json!({"id":id,"method":method,"params":params})).await?;
    while let Some(frame) = ws.next().await {
        let Message::Text(text) = frame.map_err(|e| e.to_string())? else {
            continue;
        };
        let response: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if response["id"] != id || response.get("method").is_some() {
            continue;
        }
        // Never log the peer's error text: it may echo the message body.
        if let Some(error) = response.get("error") {
            return Err(format!(
                "{method} refused (code {:?})",
                error["code"].as_i64()
            ));
        }
        return response
            .get("result")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| format!("invalid {method} result"));
    }
    Err(format!("closed before {method} reply"))
}

fn turn(thread: &str, active: Option<&Value>, text: &str) -> Result<(&'static str, Value), String> {
    let mut params =
        json!({"threadId":thread,"input":[{"type":"text","text":text,"text_elements":[]}]});
    let Some(latest) = active else {
        return Ok(("turn/start", params));
    };
    let current = &latest["data"][0];
    if current["status"] != "inProgress" {
        return Err("active turn changed".into());
    }
    let id = current["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("missing active turn id")?;
    params["expectedTurnId"] = json!(id);
    Ok(("turn/steer", params))
}

pub(crate) async fn deliver(
    path: &str,
    thread: Option<&str>,
    text: &str,
) -> Result<&'static str, String> {
    tokio::time::timeout(
        Duration::from_secs(3),
        exchange(path, thread.ok_or("no bound thread")?, text),
    )
    .await
    .map_err(|_| "app-server timeout".to_string())?
}

async fn exchange(path: &str, thread: &str, text: &str) -> Result<&'static str, String> {
    let stream = UnixStream::connect(path).await.map_err(|e| e.to_string())?;
    let (mut ws, _) = client_async("ws://localhost/", stream)
        .await
        .map_err(|e| e.to_string())?;
    let init = json!({
        "clientInfo":{"name":"pij","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}
    });
    call(&mut ws, 1, "initialize", init).await?;
    send(&mut ws, json!({"method":"initialized"})).await?;
    let loaded = call(&mut ws, 2, "thread/loaded/list", json!({})).await?;
    // Codex can also load auxiliary threads (e.g. while generating a title).
    // Never pick a thread from this list; only use the binder's exact id.
    if !loaded["data"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == thread))
    {
        return Err("seat thread is not loaded".into());
    }
    // Until the first user input a loaded thread has no persisted turns:
    // Codex rejects turns/list. A second client sees notLoaded even though
    // loaded/list above confirmed the bound thread is resident in this server.
    let info = call(
        &mut ws,
        3,
        "thread/read",
        json!({"threadId":thread,"includeTurns":false}),
    )
    .await?;
    let latest = match info["thread"]["status"]["type"].as_str() {
        Some("idle" | "notLoaded") => None,
        Some("active") => Some(
            call(
                &mut ws,
                4,
                "thread/turns/list",
                json!({"threadId":thread,"limit":1,"itemsView":"notLoaded"}),
            )
            .await?,
        ),
        _ => return Err("thread not ready".into()),
    };
    let (method, params) = turn(thread, latest.as_ref(), text)?;
    let result = call(&mut ws, 5, method, params).await?;
    let id = if method == "turn/start" {
        &result["turn"]["id"]
    } else {
        &result["turnId"]
    };
    if id.as_str().is_none_or(str::is_empty) {
        return Err(format!("missing {method} acknowledgment"));
    }
    Ok(method)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn matches_the_reply_not_a_notification_or_an_unrelated_id() {
        let (client, peer) = UnixStream::pair().unwrap();
        let server = async {
            let mut ws = tokio_tungstenite::accept_async(peer).await.unwrap();
            let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&request).unwrap()["params"]["text"],
                "line\n二"
            );
            send(&mut ws, json!({"method":"turn/started"}))
                .await
                .unwrap();
            send(&mut ws, json!({"id":1,"result":{"turnId":"wrong"}}))
                .await
                .unwrap();
            send(
                &mut ws,
                json!({"id":2,"error":{"code":-1,"message":"private"}}),
            )
            .await
            .unwrap();
        };
        let client = async {
            let (mut ws, _) = client_async("ws://localhost/", client).await.unwrap();
            let err = call(&mut ws, 2, "turn/steer", json!({"text":"line\n二"}))
                .await
                .unwrap_err();
            assert!(err.contains("refused") && !err.contains("private"));
        };
        tokio::join!(server, client);
    }

    #[test]
    fn starts_idle_and_steers_only_the_observed_turn() {
        let (method, params) = turn("t", None, "x\n\"").unwrap();
        assert_eq!(method, "turn/start");
        assert_eq!(
            params,
            json!({"threadId":"t","input":[{"type":"text","text":"x\n\"","text_elements":[]}]})
        );
        let active = json!({"data":[{"status":"inProgress","id":"a"}]});
        let (method, params) = turn("t", Some(&active), "hello").unwrap();
        assert_eq!(method, "turn/steer");
        assert_eq!(params["expectedTurnId"], "a");
        assert!(turn("t", Some(&json!({"data":[{"status":"inProgress"}]})), "x").is_err());
        assert!(turn("t", Some(&json!({"data":[]})), "x").is_err());
    }
}
