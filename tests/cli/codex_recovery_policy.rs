use super::*;

fn record(id: usize) -> Queued {
    Queued {
        owner: Some("thread".into()),
        text: String::new(),
        id: Some(id.to_string()),
        replay: true,
        ask_id: None,
    }
}

#[test]
fn parked_recovery_bounds_bodies_and_preserves_evicted_ids() {
    let mut delivery = CodexDelivery::default();
    delivery.bind("thread");
    for id in 0..33 {
        delivery.park_replay(record(id), false);
    }
    delivery.park_replay(record(33), true);
    assert_eq!(delivery.rechecks.len(), 32);
    assert_eq!(delivery.rechecks[0].record.id.as_deref(), Some("1"));
    assert!(delivery.holds(Some("thread"), "0"));
    assert!(delivery.holds(Some("thread"), "33"));
    assert!(delivery.bind("next"));
    assert!(delivery.rechecks.is_empty());
    assert!(!delivery.holds(Some("next"), "0"));
}

#[test]
fn parked_recheck_delay_doubles_to_ten_minutes() {
    let now = Instant::now();
    let mut item = ParkedReplay {
        record: record(1),
        scan: ReceiptScan::default(),
        retry_at: now,
        delay: Duration::from_secs(30),
    };
    for seconds in [60, 120, 240, 480, 600, 600] {
        item.back_off(now);
        assert_eq!(
            item.retry_at.duration_since(now),
            Duration::from_secs(seconds)
        );
    }
}

#[cfg(unix)]
async fn receipt_sink() -> (AppSink, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };

    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let indexed = Arc::new(AtomicBool::new(false));
    let visible = indexed.clone();
    tokio::spawn(async move {
        while let Some(Ok(Message::Text(request))) = server.next().await {
            let req: Value = serde_json::from_str(&request).unwrap();
            let result = match req["method"].as_str().unwrap() {
                "thread/turns/list" => {
                    json!({"data":[{"id":"new-turn","status":"interrupted"}],"nextCursor":null})
                }
                "thread/items/list" => {
                    let data = if visible.load(Ordering::SeqCst) {
                        json!([{"turnId":"new-turn","item":{"id":"user-item","type":"userMessage","clientId":"amesh:1"}}])
                    } else {
                        json!([])
                    };
                    json!({"data":data,"nextCursor":null})
                }
                _ => panic!("unexpected RPC: {req}"),
            };
            server
                .send(Message::Text(
                    json!({"id":req["id"],"result":result}).to_string().into(),
                ))
                .await
                .unwrap();
        }
    });
    (
        AppSink {
            ws,
            rpc_id: 0,
            thread_id: "thread".into(),
            active_turn: Some("new-turn".into()),
            paginated_history: Some(true),
        },
        indexed,
    )
}

#[cfg(unix)]
#[tokio::test]
async fn a_fresh_submit_does_not_retry_a_transient_interrupted_turn() {
    use std::sync::atomic::Ordering;
    let (mut sink, indexed) = receipt_sink().await;
    let mut delivery = CodexDelivery::default();
    delivery.bind("thread");
    delivery.hold(
        record(1),
        Some(Anchor::default()),
        Some("new-turn".into()),
        "thread",
    );
    let (mut queued, mut acked) = (VecDeque::new(), Vec::new());
    let more = delivery
        .receipts(
            &mut sink,
            &mut queued,
            &mut acked,
            &mut { PAGE_BUDGET },
            false,
        )
        .await
        .unwrap();
    assert!(
        !more && queued.is_empty(),
        "the first empty interrupted lookup cannot schedule another submission"
    );
    assert!(acked.is_empty() && delivery.pending.contains_key("1"));
    indexed.store(true, Ordering::SeqCst);
    delivery
        .receipts(
            &mut sink,
            &mut queued,
            &mut acked,
            &mut { PAGE_BUDGET },
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        acked,
        ["1"],
        "an earlier empty page must not hide a subsequently indexed receipt"
    );
    assert!(queued.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn an_interrupted_turn_still_retries_after_the_grace_period() {
    let (mut sink, _) = receipt_sink().await;
    let mut delivery = CodexDelivery::default();
    delivery.hold(
        record(1),
        Some(Anchor::default()),
        Some("new-turn".into()),
        "thread",
    );
    delivery.pending.get_mut("1").unwrap().retry_after = Instant::now();
    let (mut queued, mut acked) = (VecDeque::new(), Vec::new());
    let more = delivery
        .receipts(
            &mut sink,
            &mut queued,
            &mut acked,
            &mut { PAGE_BUDGET },
            false,
        )
        .await
        .unwrap();
    assert!(more);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id.as_deref(), Some("1"));
    assert!(acked.is_empty() && delivery.pending.is_empty());
    assert_eq!(delivery.retries["1"], 1);
}
