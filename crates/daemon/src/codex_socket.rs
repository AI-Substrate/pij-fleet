//! One bounded exchange per body, plus a read-only lookup after a lost reply.
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

type Socket = WebSocketStream<UnixStream>;
const BUDGET: Duration = Duration::from_secs(3);

pub(crate) struct Submission {
    pub method: &'static str,
    pub warning: Option<String>,
}

async fn send(ws: &mut Socket, value: Value) -> Result<(), String> {
    ws.send(Message::text(value.to_string()))
        .await
        .map_err(|e| e.to_string())
}

async fn call(ws: &mut Socket, id: u32, method: &str, params: Value) -> Result<Value, String> {
    send(ws, json!({"id":id,"method":method,"params":params})).await?;
    let response = reply(ws, id, method).await?;
    if let Some(reason) = refusal(&response, method) {
        return Err(reason);
    }
    response
        .get("result")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| format!("invalid {method} result"))
}

fn refusal(response: &Value, method: &str) -> Option<String> {
    // Never log the peer's error text: it may echo the message body.
    let code = response["error"]["code"].as_i64()?;
    response
        .get("result")
        .is_none()
        .then(|| format!("{method} refused (code {code})"))
}

async fn reply(ws: &mut Socket, id: u32, method: &str) -> Result<Value, String> {
    while let Some(frame) = ws.next().await {
        let Message::Text(text) = frame.map_err(|e| e.to_string())? else {
            continue;
        };
        let response: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if response["id"] != id || response.get("method").is_some() {
            continue;
        }
        return Ok(response);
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
    msg_id: &str,
) -> Result<Submission, String> {
    let thread = thread.ok_or("no bound thread")?;
    let deadline = tokio::time::Instant::now() + BUDGET;
    let (mut ws, method, mut params) =
        tokio::time::timeout_at(deadline, prepare(path, thread, text))
            .await
            .map_err(|_| "app-server setup timeout".to_string())??;
    params["clientUserMessageId"] = json!(msg_id);
    // From the first write attempt even a failed flush can mean acceptance.
    // Only a matching RPC refusal can authorize another delivery path now.
    let exchange = async {
        send(&mut ws, json!({"id":5,"method":method,"params":params})).await?;
        reply(&mut ws, 5, method).await
    };
    let accepted = Submission {
        method,
        warning: None,
    };
    let reason = match tokio::time::timeout_at(deadline, exchange).await {
        Ok(Ok(response)) => {
            if let Some(reason) = refusal(&response, method) {
                return Err(reason);
            }
            let result = &response["result"];
            let id = if method == "turn/start" {
                &result["turn"]["id"]
            } else {
                &result["turnId"]
            };
            if id.as_str().is_some_and(|id| !id.is_empty()) {
                return Ok(accepted);
            }
            "missing acknowledgment".to_string()
        }
        Ok(Err(reason)) => reason,
        Err(_) => "app-server timeout".to_string(),
    };
    drop(ws);
    if matches!(
        tokio::time::timeout(BUDGET, recorded(path, thread, msg_id)).await,
        Ok(Ok(true))
    ) {
        return Ok(accepted);
    }
    Ok(Submission {
        method,
        warning: Some(format!(
            "{method} outcome unknown ({reason}); not retried to avoid duplicate delivery"
        )),
    })
}

async fn recorded(path: &str, thread: &str, msg_id: &str) -> Result<bool, String> {
    let mut ws = connect(path, thread).await?;
    let latest = call(
        &mut ws,
        3,
        "thread/turns/list",
        json!({"threadId":thread,"limit":1,"itemsView":"full"}),
    )
    .await?;
    Ok(latest["data"][0]["items"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "userMessage" && item["clientId"] == msg_id)
    }))
}

async fn connect(path: &str, thread: &str) -> Result<Socket, String> {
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
    Ok(ws)
}

async fn prepare(
    path: &str,
    thread: &str,
    text: &str,
) -> Result<(Socket, &'static str, Value), String> {
    let mut ws = connect(path, thread).await?;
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
    Ok((ws, method, params))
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
