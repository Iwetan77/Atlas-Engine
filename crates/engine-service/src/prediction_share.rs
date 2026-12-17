// Prediction cards: someone shares the side they back on a market ("Join me in this bet"). The link
// is short (/p/{code}), its preview image is drawn here, and what the card says is a snapshot taken
// when it was shared: the market, the side, its chance and the last week of that chance.
use super::*;
use crate::asset_share::{
    bounded_text, escape, icon_data, png_response, render_card, social_image_metadata,
    social_metadata,
};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

// The chance line on the card: at most this many points from the week.
const POINTS: usize = 48;

#[derive(Clone)]
pub(super) struct PredictionShares {
    pg: Option<Arc<tokio_postgres::Client>>,
    memory: Arc<Mutex<HashMap<String, Value>>>,
    images: Arc<Mutex<HashMap<String, (Instant, Vec<u8>)>>>,
    render_slots: Arc<tokio::sync::Semaphore>,
}

impl PredictionShares {
    pub(super) async fn new(
        pg: Option<Arc<tokio_postgres::Client>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if let Some(pg) = &pg {
            pg.batch_execute(
                "CREATE TABLE IF NOT EXISTS atlas_prediction_shares(
                code TEXT PRIMARY KEY, owner TEXT NOT NULL, market_id TEXT NOT NULL, token_id TEXT NOT NULL,
                snapshot TEXT NOT NULL, UNIQUE(owner,market_id,token_id));",
            )
            .await?;
        }
        Ok(Self {
            pg,
            memory: Arc::new(Mutex::new(HashMap::new())),
            images: Arc::new(Mutex::new(HashMap::new())),
            render_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        })
    }
    // One link per person, market and side; sharing again refreshes what it shows.
    async fn save(
        &self,
        owner: &str,
        market_id: &str,
        token_id: &str,
        snapshot: &Value,
    ) -> Result<String, ApiError> {
        let text = snapshot.to_string();
        for attempt in 0..8 {
            let code = short_code(owner, market_id, token_id, attempt);
            if let Some(pg) = &self.pg {
                let saved = pg
                    .query_opt(
                        "INSERT INTO atlas_prediction_shares(code,owner,market_id,token_id,snapshot)
                         VALUES($1,$2,$3,$4,$5)
                         ON CONFLICT (owner,market_id,token_id) DO UPDATE SET snapshot=EXCLUDED.snapshot
                         RETURNING code",
                        &[&code, &owner, &market_id, &token_id, &text],
                    )
                    .await;
                match saved {
                    Ok(Some(row)) => {
                        let code: String = row.get(0);
                        self.forget_image(&code);
                        return Ok(code);
                    }
                    // Another share already has this code: try the next one.
                    Ok(None) | Err(_) => continue,
                }
            }
            let mut held = self.memory.lock().map_err(unavailable)?;
            let mine = held.get(&code).is_none_or(|s| {
                s["owner"] == owner && s["marketId"] == market_id && s["tokenId"] == token_id
            });
            if !mine {
                continue;
            }
            if held.len() >= 4096 {
                return Err(unavailable("full"));
            }
            let mut kept = snapshot.clone();
            kept["owner"] = json!(owner);
            held.insert(code.clone(), kept);
            drop(held);
            self.forget_image(&code);
            return Ok(code);
        }
        Err(unavailable("Alias collision"))
    }
    async fn get(&self, code: &str) -> Result<Value, ApiError> {
        let missing = || (StatusCode::NOT_FOUND, "This bet isn't on Atlas.".into());
        if !valid_code(code) {
            return Err(missing());
        }
        if let Some(pg) = &self.pg {
            let row = pg
                .query_opt(
                    "SELECT snapshot FROM atlas_prediction_shares WHERE code=$1",
                    &[&code],
                )
                .await
                .map_err(unavailable)?
                .ok_or_else(missing)?;
            return serde_json::from_str(row.get(0)).map_err(unavailable);
        }
        let mut found = self
            .memory
            .lock()
            .map_err(unavailable)?
            .get(code)
            .cloned()
            .ok_or_else(missing)?;
        if let Some(o) = found.as_object_mut() {
            o.remove("owner");
        }
        Ok(found)
    }
    fn forget_image(&self, code: &str) {
        if let Ok(mut images) = self.images.lock() {
            images.remove(code);
        }
    }
}

fn unavailable(_: impl std::fmt::Display) -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Sharing isn't available right now. Try again shortly.".into(),
    )
}
fn valid_code(code: &str) -> bool {
    code.len() == 8
        && code
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}
fn short_code(owner: &str, market_id: &str, token_id: &str, attempt: u8) -> String {
    let hash = Sha256::digest(format!("p\0{owner}\0{market_id}\0{token_id}\0{attempt}").as_bytes());
    URL_SAFE_NO_PAD.encode(&hash[..6])
}
fn public_url(code: &str) -> String {
    format!("https://justatlas.xyz/p/{code}")
}

// The week of one side's chance, thinned to at most POINTS values between 0 and 1. A side with no
// history of its own is the other side's complement.
fn chance_points(chart: &Value, token_id: &str) -> Vec<f64> {
    let series = chart["series"].as_array().cloned().unwrap_or_default();
    let values = |s: &Value| -> Vec<f64> {
        s["points"]
            .as_array()
            .map(|p| {
                p.iter()
                    .filter_map(|pt| pt.get(1).and_then(Value::as_f64))
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 1.0))
                    .collect()
            })
            .unwrap_or_default()
    };
    let own = series.iter().find(|s| s["tokenId"] == token_id).map(values);
    let all = match own {
        Some(v) if v.len() >= 2 => v,
        _ => match series.iter().find(|s| s["tokenId"] != token_id) {
            Some(other) if series.len() == 2 => {
                values(other).into_iter().map(|v| 1.0 - v).collect()
            }
            _ => Vec::new(),
        },
    };
    if all.len() <= POINTS {
        return all;
    }
    // Each point is the average of its stretch of the week: the line reads as a trend, not noise.
    (0..POINTS)
        .map(|i| {
            let (a, b) = (
                i * all.len() / POINTS,
                ((i + 1) * all.len() / POINTS).max(i * all.len() / POINTS + 1),
            );
            let part = &all[a..b.min(all.len())];
            part.iter().sum::<f64>() / part.len() as f64
        })
        .collect()
}

// What the card shows, from the market and its chart as they are now.
fn snapshot(
    market: &Value,
    chart: &Value,
    token_id: &str,
    handle: Option<String>,
    backed: bool,
) -> Option<Value> {
    let outcome = market["outcomes"]
        .as_array()?
        .iter()
        .find(|o| o["tokenId"] == token_id)?;
    let probability = outcome["probability"]
        .as_str()
        .and_then(|p| p.parse::<f64>().ok())
        .filter(|p| p.is_finite())?
        .clamp(0.0, 1.0);
    // Inside an event the market is one option ("Arsenal"): the event's title asks the question.
    let question = match (market["label"].as_str(), market["event"]["title"].as_str()) {
        (Some(label), Some(title)) if !label.is_empty() => format!("{title}: {label}"),
        _ => market["question"].as_str()?.to_owned(),
    };
    Some(json!({
        "marketId": market["marketId"],
        "tokenId": token_id,
        "question": question,
        "outcome": outcome["label"],
        "probability": format!("{probability:.4}"),
        "iconUrl": market["iconUrl"],
        "endDate": market["endDate"],
        "handle": handle,
        "backed": backed,
        "points": chance_points(chart, token_id),
        "sharedAtUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Create {
    market_id: String,
    token_id: String,
    // Whether the sharer holds this side: anyone can share a market, holding it or not, and the card
    // says "Join me in this bet" only when they do.
    #[serde(default)]
    backed: bool,
}

// POST /v1/prediction-shares { marketId, tokenId, backed } → { code, url, handle }: the card's link.
pub(super) async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<Create>,
) -> Result<Json<Value>, ApiError> {
    let user = app_balance::verified_wallets(&state, &headers).await?;
    let digits = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
    };
    if !digits(&input.market_id, 15) || !digits(&input.token_id, 90) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Choose a market and a side.".into(),
        ));
    }
    // What the card says comes from Polymarket through the bridge, never from the caller.
    let (market, chart) = tokio::join!(
        predictions::bridge(
            &state,
            &headers,
            "market",
            json!({"marketId": input.market_id})
        ),
        predictions::bridge(
            &state,
            &headers,
            "chart",
            json!({"marketId": input.market_id, "range": "1W"})
        ),
    );
    let market = market?;
    let chart = chart.unwrap_or(Value::Null);
    let handle = state.social.handle_of(&user.user_id).await.ok().flatten();
    let card = snapshot(&market, &chart, &input.token_id, handle, input.backed).ok_or((
        StatusCode::BAD_REQUEST,
        "Choose a side of this market.".into(),
    ))?;
    let code = state
        .prediction_shares
        .save(&user.user_id, &input.market_id, &input.token_id, &card)
        .await?;
    Ok(Json(
        json!({"code": code, "url": public_url(&code), "handle": card["handle"]}),
    ))
}

// GET /v1/prediction-shares/{code}: what a shared card says, for the page its link opens.
pub(super) async fn lookup(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let mut card = state.prediction_shares.get(&code).await?;
    card["code"] = json!(code);
    card["url"] = json!(public_url(&code));
    Ok(Json(card))
}

fn percent(p: f64) -> String {
    let n = (p * 100.0).round();
    if p > 0.0 && n < 1.0 {
        "<1%".into()
    } else if p < 1.0 && n > 99.0 {
        ">99%".into()
    } else {
        format!("{n:.0}%")
    }
}
// What a winning dollar on this side returns at the shared price ($1 pays $1.61).
fn payout_value(p: f64) -> Option<f64> {
    (0.01..=0.99).contains(&p).then(|| 1.0 / p)
}
fn card_title(card: &Value) -> String {
    let side = card["outcome"].as_str().unwrap_or("this");
    let p = card["probability"]
        .as_str()
        .and_then(|p| p.parse::<f64>().ok())
        .unwrap_or(0.0);
    let chance = percent(p);
    match (
        card["handle"].as_str(),
        card["backed"].as_bool().unwrap_or(false),
    ) {
        (Some(h), true) => format!("@{h} is backing {side} at {chance}. Join the bet on Atlas"),
        (None, true) => format!("Join me in this bet: {side} at {chance}"),
        (Some(h), false) => format!("{side} at {chance}. What's your call? From @{h} on Atlas"),
        (None, false) => format!("{side} at {chance}. What's your call?"),
    }
}

// GET /p/{code}: the app's page for the card, with its title and preview image for link unfurls.
pub(super) async fn short_share(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Response {
    let card = match state.prediction_shares.get(&code).await {
        Ok(card) => card,
        Err(e) => return e.into_response(),
    };
    let root = env::var("ATLAS_WEB_DIR").unwrap_or_else(|_| "crates/engine-service/web".into());
    let path = std::path::PathBuf::from(root).join("p/[code].html");
    let html = match tokio::task::spawn_blocking(move || std::fs::read_to_string(path)).await {
        Ok(Ok(html)) => html,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let url = public_url(&code);
    let description = card["question"].as_str().unwrap_or("A prediction on Atlas");
    let html = social_metadata(&html, &card_title(&card), description, &url);
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        social_image_metadata(&html, &format!("{url}/card.png")),
    )
        .into_response()
}

// Words onto lines of at most `width` characters, at most `lines` of them (the last cut with …).
fn wrap(text: &str, width: usize, lines: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let next = if line.is_empty() {
            word.to_owned()
        } else {
            format!("{line} {word}")
        };
        if next.chars().count() <= width || line.is_empty() {
            line = next;
        } else {
            out.push(std::mem::take(&mut line));
            line = word.to_owned();
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    if out.len() > lines {
        out.truncate(lines);
        let last = out.pop().unwrap_or_default();
        out.push(format!(
            "{}…",
            last.chars()
                .take(width.saturating_sub(1))
                .collect::<String>()
                .trim_end()
        ));
    }
    out.into_iter()
        .map(|l| l.chars().take(width + 1).collect())
        .collect()
}

// The week's chance as a smooth line across the card's whole width, glowing over a pink fill
// that runs to the bottom edge. The line keeps between `top` and `bottom`.
fn spark(points: &[f64], top: f64, bottom: f64) -> String {
    if points.len() < 2 {
        return String::new();
    }
    let (lo, hi) = points
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
    // A flat week still draws as a gentle line, not a ruler.
    let pad = ((hi - lo) * 0.15).max(0.04);
    let (lo, hi) = ((lo - pad).max(0.0), (hi + pad).min(1.0));
    let at: Vec<(f64, f64)> = points
        .iter()
        .enumerate()
        .map(|(i, v)| {
            (
                1200.0 * i as f64 / (points.len() - 1) as f64,
                bottom - (bottom - top) * (v - lo) / (hi - lo).max(1e-6),
            )
        })
        .collect();
    // Through every point, as a Catmull-Rom curve.
    let mut d = format!("M{:.1},{:.1}", at[0].0, at[0].1);
    for i in 0..at.len() - 1 {
        let (p0, p1, p2) = (at[i.saturating_sub(1)], at[i], at[i + 1]);
        let p3 = at[(i + 2).min(at.len() - 1)];
        d += &format!(
            " C{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}",
            p1.0 + (p2.0 - p0.0) / 6.0,
            p1.1 + (p2.1 - p0.1) / 6.0,
            p2.0 - (p3.0 - p1.0) / 6.0,
            p2.1 - (p3.1 - p1.1) / 6.0,
            p2.0,
            p2.1
        );
    }
    format!(
        "<path d='{d} L1200,630 L0,630 Z' fill='url(#area)'/>\
         <path d='{d}' fill='none' stroke='#FF2E7E' stroke-width='12' opacity='.55' filter='url(#glow)'/>\
         <path d='{d}' fill='none' stroke='#FF8AB5' stroke-width='4' stroke-linecap='round'/>"
    )
}

// The question in lines that fit beside the artwork: three at 46px, or four at 38px when longer.
fn question_lines(question: &str) -> (Vec<String>, u32) {
    let large = wrap(question, 22, 3);
    if !large.last().is_some_and(|l| l.ends_with('…')) {
        return (large, 46);
    }
    (wrap(question, 27, 4), 38)
}

// The poster names Atlas, not the link: the link travels in the message it's shared with.
fn card_svg(card: &Value, icon: Option<&str>) -> String {
    let p = card["probability"]
        .as_str()
        .and_then(|p| p.parse::<f64>().ok())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let raw_side = card["outcome"].as_str().unwrap_or("Yes").to_uppercase();
    let side = bounded_text(&raw_side, 16);
    let side_width = raw_side.chars().count().min(16) as f64 * 15.5 + 44.0;
    let (lines, size) = question_lines(card["question"].as_str().unwrap_or(""));
    let step = size as usize + size as usize / 12 + 4;
    let question: String = lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            format!(
                "<text x='172' y='{}' font-family='Space Grotesk' font-size='{size}' font-weight='700' letter-spacing='-1.2' fill='white'>{}</text>",
                220 + i * step,
                escape(l)
            )
        })
        .collect();
    let backed = card["backed"].as_bool().unwrap_or(false);
    let ask = if backed {
        "Join me in this bet"
    } else {
        "What's your call?"
    };
    let who = card["handle"].as_str().map(|h| {
        let label = if backed { format!("@{h} is in") } else { format!("from @{h}") };
        let x = 1128.0 - label.chars().count() as f64 * 11.9 - 28.0;
        let initial = h.chars().next().unwrap_or('A').to_uppercase().to_string();
        format!(
            "<circle cx='{x:.0}' cy='82' r='18' fill='#FF2E7E'/><text x='{x:.0}' y='89' text-anchor='middle' font-family='Space Grotesk' font-size='17' font-weight='700' fill='white'>{}</text>\
             <text x='1128' y='90' text-anchor='end' font-size='22' font-weight='700' fill='white'>{}</text>",
            escape(&initial),
            escape(&label)
        )
    });
    let points: Vec<f64> = card["points"]
        .as_array()
        .map(|p| p.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let art = icon
        .map(|data| {
            format!(
                "<image x='72' y='150' width='76' height='76' href='{}' clip-path='url(#icon)'/>",
                escape(data)
            )
        })
        .unwrap_or_else(|| {
            "<rect x='72' y='150' width='76' height='76' rx='20' fill='url(#mono)'/>".into()
        });
    let pay = match payout_value(p) {
        Some(v) => format!(
            "<tspan>$1 pays </tspan><tspan fill='#FF8AB5'>${v:.2}</tspan><tspan> if right</tspan>"
        ),
        None => "Predictions on Atlas".into(),
    };
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630">
    <defs>
    <radialGradient id="bg" cx="1020" cy="700" r="1150" gradientUnits="userSpaceOnUse"><stop stop-color="#4A1030"/><stop offset=".45" stop-color="#1A0D16"/><stop offset="1" stop-color="#0D0A0F"/></radialGradient>
    <linearGradient id="mono" x1="0" y1="0" x2="1" y2="1"><stop stop-color="#FF2E7E"/><stop offset="1" stop-color="#7A1F49"/></linearGradient>
    <linearGradient id="area" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#FF2E7E" stop-opacity=".55"/><stop offset="1" stop-color="#FF2E7E" stop-opacity="0"/></linearGradient>
    <linearGradient id="shade" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#0D0A0F" stop-opacity="0"/><stop offset="1" stop-color="#0D0A0F" stop-opacity=".85"/></linearGradient>
    <linearGradient id="chance" x1="0" y1="0" x2="0" y2="1"><stop offset=".3" stop-color="#FFFFFF"/><stop offset="1" stop-color="#FF8AB5"/></linearGradient>
    <filter id="glow" x="-10%" y="-50%" width="120%" height="200%"><feGaussianBlur stdDeviation="10"/></filter>
    <clipPath id="icon"><rect x="72" y="150" width="76" height="76" rx="20"/></clipPath>
    </defs>
    <rect width="1200" height="630" fill="url(#bg)"/>
    {spark}
    <rect x="0" y="510" width="1200" height="120" fill="url(#shade)"/>
    <g font-family="Inter">
      <text x="72" y="98" font-family="Space Grotesk" font-size="34" font-weight="700" letter-spacing="-.5" fill="#FF2E7E">atlas.</text>
      {who}
      {art}
      <text x="172" y="172" font-size="20" font-weight="700" fill="#FF8AB5">{ask}</text>
      {question}
      <rect x="{side_x:.0}" y="118" width="{side_width:.0}" height="44" rx="22" fill="white"/>
      <text x="{side_mid:.0}" y="148" text-anchor="middle" font-family="Space Grotesk" font-size="22" font-weight="700" letter-spacing=".5" fill="#0D0A0F">{side}</text>
      <text x="1134" y="332" text-anchor="end" font-family="Space Grotesk" font-size="190" font-weight="700" letter-spacing="-9" fill="url(#chance)">{chance}</text>
      <text x="72" y="578" font-family="Space Grotesk" font-size="30" font-weight="700" fill="white">{pay}</text>
      <text x="1128" y="576" text-anchor="end" font-size="22" font-weight="700" fill="white" fill-opacity=".75">justatlas.xyz</text>
    </g></svg>"##,
        spark = spark(&points, 440.0, 560.0),
        who = who.unwrap_or_default(),
        ask = ask,
        side_x = 1128.0 - side_width,
        side_mid = 1128.0 - side_width / 2.0,
        chance = escape(&percent(p)),
    )
}

// GET /p/{code}/card.png: the 1200×630 preview a chat app shows for the link.
pub(super) async fn card(State(state): State<AppState>, Path(code): Path<String>) -> Response {
    let shares = &state.prediction_shares;
    let snapshot = match shares.get(&code).await {
        Ok(card) => card,
        Err(e) => return e.into_response(),
    };
    let cached = shares.images.lock().ok().and_then(|cache| {
        cache
            .get(&code)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(300))
            .map(|(_, bytes)| bytes.clone())
    });
    if let Some(png) = cached {
        return png_response(png);
    }
    let Ok(Ok(_permit)) =
        tokio::time::timeout(Duration::from_secs(5), shares.render_slots.acquire()).await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let icon = icon_data(&snapshot).await;
    let svg = card_svg(&snapshot, icon.as_deref());
    let png = match tokio::task::spawn_blocking(move || render_card(&svg)).await {
        Ok(Ok(png)) => png,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return unavailable(e).into_response(),
    };
    if let Ok(mut cache) = shares.images.lock() {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(code, (Instant::now(), png.clone()));
    }
    png_response(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn market() -> Value {
        json!({"marketId":"123","question":"Will Arsenal win the Premier League?","iconUrl":null,"endDate":"2027-05-24",
            "outcomes":[{"label":"Yes","tokenId":"11","probability":"0.62"},{"label":"No","tokenId":"22","probability":"0.38"}]})
    }
    fn chart() -> Value {
        json!({"series":[{"tokenId":"11","points":[[1,0.5],[2,0.55],[3,0.62]]},{"tokenId":"22","points":[]}]})
    }

    #[test]
    fn a_card_is_the_side_its_chance_and_its_week() {
        let card = snapshot(&market(), &chart(), "11", Some("ada".into()), true).unwrap();
        assert_eq!(card["outcome"], "Yes");
        assert_eq!(card["probability"], "0.6200");
        assert_eq!(card["points"], json!([0.5, 0.55, 0.62]));
        assert_eq!(
            card_title(&card),
            "@ada is backing Yes at 62%. Join the bet on Atlas"
        );
        // No has no history of its own here: it's Yes's complement.
        let no = snapshot(&market(), &chart(), "22", None, true).unwrap();
        let points: Vec<f64> = no["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert!((points[2] - 0.38).abs() < 1e-9);
        assert_eq!(card_title(&no), "Join me in this bet: No at 38%");
        assert!(snapshot(&market(), &chart(), "99", None, true).is_none());
        // Shared without a bet: an ask, not "join me".
        let open = snapshot(&market(), &chart(), "11", Some("ada".into()), false).unwrap();
        assert_eq!(
            card_title(&open),
            "Yes at 62%. What's your call? From @ada on Atlas"
        );
        assert!(card_svg(&open, None).contains("What's your call?"));
    }

    #[test]
    fn an_option_in_an_event_says_the_event() {
        let mut m = market();
        m["label"] = json!("Arsenal");
        m["event"] = json!({"title":"Premier League winner"});
        assert_eq!(
            snapshot(&m, &chart(), "11", None, true).unwrap()["question"],
            "Premier League winner: Arsenal"
        );
    }

    #[test]
    fn the_week_is_thinned_and_long_questions_wrap() {
        let long = json!({"series":[{"tokenId":"1","points":(0..200).map(|i| json!([i, i as f64 / 200.0])).collect::<Vec<_>>()}]});
        let points = chance_points(&long, "1");
        assert_eq!(points.len(), POINTS);
        assert!(points[0] < 0.01 && points[POINTS - 1] > 0.98);
        let lines = wrap("Will the price of Bitcoin be above one hundred and fifty thousand dollars on December 31 2026 at noon New York time, as Coinbase reports it", 27, 4);
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|l| l.chars().count() <= 28));
        assert!(lines[3].ends_with('…'));
        assert_eq!(percent(0.004), "<1%");
        assert_eq!(payout_value(0.5), Some(2.0));
        assert!(payout_value(0.999).is_none());
        assert_eq!(question_lines("Will Arsenal win the Premier League?").1, 46);
    }

    #[test]
    fn the_preview_renders() {
        let card = snapshot(&market(), &chart(), "11", Some("ada".into()), true).unwrap();
        let svg = card_svg(&card, None);
        let png = render_card(&svg).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        if let Ok(dir) = std::env::var("ATLAS_CARD_OUT") {
            std::fs::write(format!("{dir}/prediction-card.png"), png).unwrap();
        }
    }

    // Live: ATLAS_CARD_MARKET=<id> ATLAS_CARD_OUT=<dir> cargo test -p engine-service live_card -- --ignored
    // Draws a real market's card from Polymarket (reads only).
    #[tokio::test]
    #[ignore]
    async fn live_card() {
        let id = std::env::var("ATLAS_CARD_MARKET").unwrap();
        let http = reqwest::Client::new();
        let m: Value = http
            .get(format!("https://gamma-api.polymarket.com/markets/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = |k: &str| serde_json::from_str::<Vec<String>>(m[k].as_str().unwrap()).unwrap();
        let (labels, prices, ids) = (
            list("outcomes"),
            list("outcomePrices"),
            list("clobTokenIds"),
        );
        let market = json!({"marketId": id, "question": m["question"], "iconUrl": m["icon"], "endDate": m["endDate"],
            "outcomes": labels.iter().zip(&prices).zip(&ids).map(|((l, p), t)| json!({"label": l, "tokenId": t, "probability": p})).collect::<Vec<_>>()});
        let h: Value = http
            .get(format!("https://data-api.polymarket.com/v2/prices-history?token_id={}&interval=1w&bucket_seconds=1800", ids[0]))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let points: Vec<Value> = h["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| json!([p["timestamp"], p["price"]]))
            .collect();
        let chart = json!({"series": [{"tokenId": ids[0], "points": points}]});
        let card = snapshot(&market, &chart, &ids[0], Some("ada".into()), true).unwrap();
        let icon = icon_data(&card).await;
        assert!(icon.is_some(), "the market's artwork should load");
        let png = render_card(&card_svg(&card, icon.as_deref())).unwrap();
        std::fs::write(
            format!(
                "{}/prediction-live.png",
                std::env::var("ATLAS_CARD_OUT").unwrap()
            ),
            png,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_link_is_one_per_person_market_and_side() {
        let shares = PredictionShares::new(None).await.unwrap();
        let card = snapshot(&market(), &chart(), "11", None, true).unwrap();
        let a = shares
            .save("did:privy:a", "123", "11", &card)
            .await
            .unwrap();
        assert_eq!(
            shares
                .save("did:privy:a", "123", "11", &card)
                .await
                .unwrap(),
            a
        );
        assert_ne!(
            shares
                .save("did:privy:b", "123", "11", &card)
                .await
                .unwrap(),
            a
        );
        let found = shares.get(&a).await.unwrap();
        assert_eq!(found["outcome"], "Yes");
        assert!(found.get("owner").is_none());
        assert!(shares.get("nope").await.is_err());
    }
}
