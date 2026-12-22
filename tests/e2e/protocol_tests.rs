//! Protocol-level behaviour: what the gateway answers when a client misbehaves.

use super::*;

/// A frame the gateway cannot parse must still get an answer.
///
/// It used to be logged and dropped: the client had sent a request id and was
/// left waiting out its own timeout, unable to tell a bad frame from a slow
/// gateway. The frame is the problem, not the connection, so the connection
/// stays open.
#[tokio::test]
#[serial]
async fn malformed_frames_are_answered_and_keep_the_connection() {
    let port = free_port();
    start_test_gateway(port, false).await;
    let mut client = FrontendSimulator::connect(port).await;

    // Not JSON at all — nothing to correlate the answer with.
    let resp = client
        .send_raw_and_read_response("{ this is not json")
        .await;
    assert_eq!(resp["ok"], false, "a malformed frame must be answered: {resp}");
    assert_eq!(resp["error"]["code"], "INVALID_JSON");

    // Valid JSON, wrong shape: the id is readable, so it must come back.
    let resp = client
        .send_raw_and_read_response(r#"{"type":"req","id":"correlate-me","nope":1}"#)
        .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["id"], "correlate-me", "the error must carry the request id");
    assert_eq!(resp["error"]["code"], "INVALID_JSON");

    // And the session survived both.
    let health = client.request("health", json!(null)).await;
    assert_eq!(health["ok"], true, "the connection must still work: {health}");
}

/// A connection that floods is refused, and one that keeps going is hung up.
///
/// The REST rate limiter sees one request per WebSocket connection, so it
/// cannot bound what a client does *inside* one; the per-frame bucket is what
/// does. The whole flood is sent before a single response is read — any round
/// trip mid-send is time the bucket refills through — and the refusals are
/// answered rather than dropped: a client over its budget is still waiting
/// on ids.
#[tokio::test]
#[serial]
async fn a_flood_of_requests_is_refused() {
    let port = free_port();
    start_test_gateway(port, false).await;
    let mut client = FrontendSimulator::connect(port).await;

    // Burst 1200, plus a little: enough to spend it and collect the refusals.
    // Send everything before reading anything — every read between sends is a
    // round trip, and 600 frames/s of refill during five batch waits could
    // cover the 50-frame slack on a loaded runner, letting the whole flood
    // through. A true burst arrives faster than the bucket refills.
    let total = 1_250;
    // Drain responses while sending so a full server-side write buffer cannot
    // throttle the burst on slower runners (which lets the token bucket refill
    // between frames and hides the refusal/close path).
    let FrontendSimulator { mut write, mut read, .. } = client;
    let sender = async {
        for i in 0..total {
            let frame = format!(r#"{{"type":"req","id":"flood-{i}","method":"ping"}}"#);
            let _ = write.send(Message::Text(frame.into())).await;
        }
    };
    let receiver = async {
        let mut refusals = 0;
        let mut answered = 0;
        let mut closed = false;
        while answered < total {
            let next = timeout(Duration::from_secs(5), read.next()).await;
            match next {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(resp) = serde_json::from_str::<serde_json::Value>(&text) {
                        if resp.get("type").and_then(|v| v.as_str()) == Some("res") {
                            answered += 1;
                            if resp["error"]["code"] == "RATE_LIMITED" {
                                refusals += 1;
                            }
                        }
                    }
                }
                Ok(Some(Ok(_))) => {}
                _ => {
                    closed = true;
                    break;
                }
            }
        }
        (refusals, answered, closed)
    };
    let (_, (refusals, answered, closed)) = tokio::join!(sender, receiver);

    assert!(
        refusals > 0,
        "1250 requests through a 1200-frame burst must be refused at some point \
         (answered {answered})"
    );
    assert!(closed, "a client that keeps sending after the refusals is disconnected");
}
