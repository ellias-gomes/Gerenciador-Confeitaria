use std::convert::Infallible;
use std::time::Duration;

use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
    Router,
};
use chrono::{SecondsFormat, Utc};
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::json;
use tokio_stream::wrappers::BroadcastStream;

use crate::middleware::auth::AuthUser;
use crate::AppState;

async fn sse_events(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let team_id = auth.team_id();
    let (rx, guard) = state.events.subscribe(team_id);

    let initial_payload = json!({
        "ok": true,
        "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })
    .to_string();

    let initial = stream::once(async move {
        Ok::<Event, Infallible>(Event::default().event("connected").data(initial_payload))
    });

    // Keep `_guard` alive for the full lifetime of the stream so dropping the client decrements count.
    let updates = BroadcastStream::new(rx).filter_map(move |msg| {
        let _keep_alive_guard = &guard;
        let out = match msg {
            Ok(m) => {
                if m.team_id.is_none() || m.team_id == Some(team_id) {
                    Some(Ok::<Event, Infallible>(
                        Event::default().event("sync").data(m.payload),
                    ))
                } else {
                    None
                }
            }
            Err(_) => None,
        };
        std::future::ready(out)
    });

    let combined = initial.chain(updates);

    Sse::new(combined).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(25))
            .text("ping"),
    )
}

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(sse_events))
}
