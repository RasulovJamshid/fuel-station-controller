use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atg::TankLevels;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use site_config::ShiftMode;
use site_config::{FuelingPositionConfig, Protocol, SiteConfig};
use sqlx::SqlitePool;
use tokio::sync::{broadcast, mpsc, RwLock};
use tower_http::trace::TraceLayer;
use types::{
    AuthorizeCmd, CloseStoppedTxCmd, CreateOperatorCmd, EndShiftCmd, FpSnapshot, FpState, FpStatus,
    HandoverCmd, NozzleSnapshot, Operator, Preset, ProductSnapshot, Shift, ShiftSlot, SiteSnapshot,
    StartShiftCmd, StopCmd, StopSource, Transaction, TxStatus, TxSummary, UpdateAllPricesCmd,
    WsEvent,
};

use crate::admin::AdminSessions;
use crate::api::admin;
use crate::api::ws::ws_upgrade;
use crate::db::{queries, shift_queries};
use crate::engine::{DispatchCommand, RuntimeFp};
use crate::shifts::ShiftCoordinator;
use crate::sync::SharedSyncStatus;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<RwLock<SiteConfig>>,
    pub config_path: PathBuf,
    pub runtimes: Arc<RwLock<HashMap<u8, RuntimeFp>>>,
    pub events: broadcast::Sender<WsEvent>,
    pub commands: mpsc::Sender<DispatchCommand>,
    pub pool: SqlitePool,
    pub shifts: Arc<ShiftCoordinator>,
    pub admin_sessions: AdminSessions,
    pub started: Instant,
    pub sync_status: SharedSyncStatus,
    /// Live ATG tank levels keyed by product_id. Empty map when ATG is not configured.
    pub tank_levels: TankLevels,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/config", get(get_config))
        .route("/status", get(get_status))
        .route("/status/:fp_id", get(get_status_one))
        .route("/authorize", post(authorize))
        .route("/dispenser/:fp_id/preauthorize", post(preauthorize))
        .route("/dispenser/:fp_id/cancel-preauth", post(cancel_preauth))
        .route("/dispenser/:fp_id/close", post(close_stopped_tx))
        .route("/dispenser/:fp_id/dismiss", post(dismiss_lane))
        .route("/stop", post(stop))
        .route("/estop", post(emergency_stop))
        .route("/emergency-stop", post(estop_alias))
        .route("/reset", post(reset_all))
        .route("/totals/refresh", post(refresh_totals))
        .route("/prices", post(update_prices))
        .route("/products", get(get_products))
        .route("/transactions", get(get_transactions))
        .route("/transactions/summary", get(get_transactions_summary))
        .route("/transactions/:id", get(get_transaction))
        .route("/shifts/current", get(get_current_shift))
        .route("/shifts/start", post(start_shift))
        .route("/shifts/end", post(end_shift))
        .route("/shifts/handover", post(handover_shift))
        .route("/shifts", get(list_shifts))
        .route("/shifts/:id", get(get_shift))
        .route("/shifts/:id/report", get(shift_report))
        .route("/operators", get(list_operators).post(create_operator))
        .route("/sync/status", get(get_sync_status))
        .route("/admin/sync-config", post(update_sync_config))
        .route(
            "/admin/atg-config",
            get(get_atg_config).post(update_atg_config),
        )
        .route("/admin/atg-discover", get(atg_discover))
        .route("/ws", get(ws_handler))
        .merge(admin::router())
        .merge(crate::api::forecourt::router())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn ws_handler(ws: WebSocketUpgrade, State(st): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| ws_upgrade(socket, st))
}

fn price_from_cfg(st: &AppState, byte: u8, nozzle_index: u8) -> Option<u32> {
    // Blocking read for use inside sync closures — callers are already in async handlers
    // but or_else closures cannot await; price lookup is in-memory.
    st.cfg
        .try_read()
        .ok()
        .and_then(|cfg| cfg.price_for(byte, nozzle_index))
}

async fn fp_config(
    st: &AppState,
    fp_id: &str,
) -> Result<FuelingPositionConfig, (StatusCode, String)> {
    st.cfg
        .read()
        .await
        .position_by_id(fp_id)
        .cloned()
        .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("unknown fp_id {fp_id}")))
}

fn protocol_str(p: &Protocol) -> String {
    serde_json::to_value(p)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| format!("{p:?}"))
}

fn site_snapshot(
    cfg: &SiteConfig,
    live: &std::collections::HashMap<String, types::TankLiveLevel>,
) -> SiteSnapshot {
    let positions: Vec<FpSnapshot> = cfg
        .positions_in_display_order()
        .into_iter()
        .map(|fp| {
            let nozzles: Vec<NozzleSnapshot> = fp
                .nozzles
                .iter()
                .map(|n| {
                    let pr = cfg.product(n.product_id);
                    NozzleSnapshot {
                        index: n.index,
                        product_id: n.product_id,
                        product_name: pr.map(|p| p.name.clone()).unwrap_or_default(),
                        product_color: pr.map(|p| p.color.clone()).unwrap_or_default(),
                        price: n.price,
                        active: n.active,
                    }
                })
                .collect();
            FpSnapshot {
                fp_id: fp.id.clone(),
                label: fp.label.clone(),
                address_byte: fp.address_byte,
                active: fp.active,
                nozzles,
            }
        })
        .collect();
    let products: Vec<ProductSnapshot> = cfg
        .products
        .iter()
        .map(|p| ProductSnapshot {
            id: p.id,
            name: p.name.clone(),
            color: p.color.clone(),
            unit: p.unit.clone(),
        })
        .collect();
    let shift_mode = match cfg.shifts.mode {
        ShiftMode::Disabled => "disabled",
        ShiftMode::Manual => "manual",
        ShiftMode::Scheduled => "scheduled",
    }
    .to_string();
    let shift_schedule: Vec<ShiftSlot> = cfg
        .shifts
        .scheduled
        .iter()
        .map(|s| ShiftSlot {
            name: s.name.clone(),
            start: s.start.clone(),
            end: s.end.clone(),
        })
        .collect();
    let tanks = atg::snapshots(cfg, live, chrono::Utc::now().timestamp_millis());
    SiteSnapshot {
        site_id: cfg.site.id.clone(),
        site_name: cfg.site.name.clone(),
        protocol: protocol_str(&cfg.connection.protocol),
        positions,
        products,
        tanks,
        shift_mode,
        shift_schedule,
        require_operator_pin: cfg.shifts.require_operator_pin,
        default_auth_mode: cfg.ui.default_auth_mode.clone(),
        preauth_timeout_seconds: cfg.ui.preauth_timeout_seconds,
        use_cancel_mode: cfg.ui.use_cancel_mode,
    }
}

/// Ensure `stopped_context` exists, loading from DB after restart if needed.
///
/// Closing is the only operation left on a stopped lane, so the stop source no
/// longer gates anything — a rehydrated row is treated as a terminal app stop.
async fn ensure_stopped_context(
    rt: &mut RuntimeFp,
    fp_id: &str,
    stopped_tx_id: &str,
    pool: &SqlitePool,
) -> Result<(), String> {
    if let Some(sc) = rt.stopped_context.as_ref() {
        if sc.stopped_tx_id != stopped_tx_id {
            return Err("stopped_tx_id does not match this lane".into());
        }
        return Ok(());
    }
    let tx = queries::get_transaction(pool, stopped_tx_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("transaction {stopped_tx_id} not found"))?;
    if tx.fp_id != fp_id {
        return Err("transaction belongs to another fueling position".into());
    }
    if !matches!(tx.status, TxStatus::Stopped) {
        return Err("transaction is not STOPPED (already finalized)".to_string());
    }
    let preset = rt.last_preset.clone();
    rt.rehydrate_stopped_context(&tx, preset, StopSource::AppFinal);
    Ok(())
}

fn validate_preset(preset: &Preset) -> Result<(), (StatusCode, String)> {
    match preset {
        Preset::Str(s) if s.eq_ignore_ascii_case("full") => Ok(()),
        Preset::Str(_) => Err((
            StatusCode::BAD_REQUEST,
            "preset string must be \"full\" (use a JSON number for volume or amount)".into(),
        )),
        Preset::Volume(v) => {
            if *v <= 0.0 || *v > 10_000.0 {
                Err((
                    StatusCode::BAD_REQUEST,
                    "volume preset must be in (0, 10000] litres".into(),
                ))
            } else {
                Ok(())
            }
        }
        Preset::Amount(a) => {
            if *a == 0 || *a > 500_000_000_000 {
                Err((
                    StatusCode::BAD_REQUEST,
                    "amount preset must be a positive sum (minor units) within limits".into(),
                ))
            } else {
                Ok(())
            }
        }
    }
}

fn validate_shelf_minimum(
    preset: &Preset,
    price: u32,
    unit: &str,
) -> Result<(), (StatusCode, String)> {
    let liquid = matches!(
        unit.trim().to_lowercase().as_str(),
        "l" | "litre" | "liter" | "litres" | "liters" | "л" | "литр"
    );
    if liquid
        && (matches!(preset, Preset::Volume(v) if *v < 2.0)
            || matches!(preset, Preset::Amount(a) if *a < u64::from(price) * 2))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "SHELF minimum dose is 2 litres ({} sum at the selected price)",
                u64::from(price) * 2
            ),
        ));
    }
    Ok(())
}

fn validate_shelf_preset(preset: &Preset) -> Result<(), (StatusCode, String)> {
    match preset {
        Preset::Str(value) if value.eq_ignore_ascii_case("full") => Ok(()),
        Preset::Volume(volume) if *volume >= 0.01 && *volume <= 9_999.99 => Ok(()),
        Preset::Amount(amount) if *amount > 0 && *amount <= shelf_v22::MAX_DOSE as u64 => Ok(()),
        Preset::Volume(_) => Err((
            StatusCode::BAD_REQUEST,
            "SHELF V2.2 volume preset must be positive, representable in 0.01 product volume units, and at most 9999.99".into(),
        )),
        Preset::Amount(_) => Err((
            StatusCode::BAD_REQUEST,
            format!(
                "SHELF V2.2 amount preset must be between 1 and {}",
                shelf_v22::MAX_DOSE
            ),
        )),
        Preset::Str(_) => Err((
            StatusCode::BAD_REQUEST,
            "unsupported SHELF preset".into(),
        )),
    }
}

#[cfg(test)]
mod shelf_preset_tests {
    use super::*;

    #[test]
    fn petrol_minimum_uses_selected_price_and_leaves_gas_unchanged() {
        for price in [11600, 17000, 16000] {
            assert!(validate_shelf_minimum(
                &Preset::Amount(u64::from(price) * 2 - 1),
                price,
                "litre"
            )
            .is_err());
            assert!(
                validate_shelf_minimum(&Preset::Amount(u64::from(price) * 2), price, "litre")
                    .is_ok()
            );
        }
        assert!(validate_shelf_minimum(&Preset::Volume(1.99), 11600, "L").is_err());
        assert!(validate_shelf_minimum(&Preset::Volume(2.0), 11600, "L").is_ok());
        assert!(validate_shelf_minimum(&Preset::Volume(0.5), 11600, "m³").is_ok());
        assert!(validate_shelf_minimum(&Preset::Str("full".into()), 11600, "litre").is_ok());
    }

    #[test]
    fn small_shelf_presets_are_allowed_but_invalid_wire_quantities_are_rejected() {
        for volume in [0.01, 0.5, 1.0, 2.99, 9999.99] {
            assert!(validate_shelf_preset(&Preset::Volume(volume)).is_ok());
        }
        for volume in [0.0, -1.0, 0.001, 10000.0, f64::NAN, f64::INFINITY] {
            assert!(validate_shelf_preset(&Preset::Volume(volume)).is_err());
        }
    }
}

async fn get_current_shift(State(st): State<AppState>) -> Result<Json<Option<Shift>>, StatusCode> {
    let Some(shift) = st.shifts.current().await else {
        return Ok(Json(None));
    };
    st.shifts
        .report(&shift.id)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn start_shift(
    State(st): State<AppState>,
    Json(cmd): Json<StartShiftCmd>,
) -> Result<Json<Shift>, (StatusCode, String)> {
    let shift = st
        .shifts
        .start(cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let _ = st.events.send(WsEvent::ShiftStarted(shift.clone()));
    Ok(Json(shift))
}

async fn end_shift(
    State(st): State<AppState>,
    Json(cmd): Json<EndShiftCmd>,
) -> Result<Json<Shift>, (StatusCode, String)> {
    let shift = st
        .shifts
        .end(cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let _ = st.events.send(WsEvent::ShiftEnded(shift.clone()));
    Ok(Json(shift))
}

async fn handover_shift(
    State(st): State<AppState>,
    Json(cmd): Json<HandoverCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (outgoing, incoming) = st
        .shifts
        .handover(cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let _ = st.events.send(WsEvent::ShiftHandover {
        outgoing: Box::new(outgoing.clone()),
        incoming: Box::new(incoming.clone()),
    });
    Ok(Json(serde_json::json!({
        "outgoing": outgoing,
        "incoming": incoming,
    })))
}

#[derive(serde::Deserialize)]
pub struct ShiftListParams {
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

async fn list_shifts(
    State(st): State<AppState>,
    Query(q): Query<ShiftListParams>,
) -> Result<Json<Vec<Shift>>, (StatusCode, String)> {
    let limit = q.limit.unwrap_or(20).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows = shift_queries::list_shifts(&st.pool, limit, offset, q.status.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

async fn get_shift(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Shift>, StatusCode> {
    shift_queries::get_shift(&st.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn shift_report(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Shift>, StatusCode> {
    st.shifts
        .report(&id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn list_operators(
    State(st): State<AppState>,
) -> Result<Json<Vec<Operator>>, (StatusCode, String)> {
    let rows = shift_queries::list_operators(&st.pool)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

async fn create_operator(
    State(st): State<AppState>,
    Json(cmd): Json<CreateOperatorCmd>,
) -> Result<Json<Operator>, (StatusCode, String)> {
    let op = shift_queries::insert_operator_stub(&st.pool, &cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(op))
}

#[derive(Serialize)]
pub struct HealthBody {
    pub status: &'static str,
    pub site: String,
    pub uptime_s: u64,
    pub config_path: String,
}

pub async fn health(State(st): State<AppState>) -> Json<HealthBody> {
    let site = st.cfg.read().await.site.id.clone();
    Json(HealthBody {
        status: "ok",
        site,
        uptime_s: st.started.elapsed().as_secs(),
        config_path: st.config_path.display().to_string(),
    })
}

pub async fn get_config(State(st): State<AppState>) -> Json<SiteSnapshot> {
    let cfg = st.cfg.read().await;
    let live = st.tank_levels.read().await;
    Json(site_snapshot(&cfg, &live))
}

pub async fn get_status(State(st): State<AppState>) -> Json<Vec<FpState>> {
    let map = st.runtimes.read().await;
    let mut v: Vec<FpState> = map.values().map(|r| r.snapshot_state()).collect();
    v.sort_by(|a, b| a.fp_id.cmp(&b.fp_id));
    Json(v)
}

pub async fn get_status_one(
    State(st): State<AppState>,
    Path(fp_id): Path<String>,
) -> Result<Json<FpState>, StatusCode> {
    let map = st.runtimes.read().await;
    for r in map.values() {
        if r.state.fp_id == fp_id {
            return Ok(Json(r.snapshot_state()));
        }
    }
    Err(StatusCode::NOT_FOUND)
}

pub async fn get_products(State(st): State<AppState>) -> Json<Vec<ProductSnapshot>> {
    let cfg = st.cfg.read().await;
    let v: Vec<ProductSnapshot> = cfg
        .products
        .iter()
        .map(|p| ProductSnapshot {
            id: p.id,
            name: p.name.clone(),
            color: p.color.clone(),
            unit: p.unit.clone(),
        })
        .collect();
    Json(v)
}

pub async fn authorize(
    State(st): State<AppState>,
    Json(cmd): Json<AuthorizeCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let fp = fp_config(&st, &cmd.fp_id).await?;
    validate_preset(&cmd.preset)?;
    let is_shelf = st.cfg.read().await.connection.protocol == Protocol::ShelfV22;
    if is_shelf {
        validate_shelf_preset(&cmd.preset)?;
    }
    if let Some(p) = cmd.price_override {
        if p == 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                "price_override must be greater than zero".into(),
            ));
        }
        if is_shelf && p > shelf_v22::MAX_PRICE {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("SHELF V2.2 price must not exceed {}", shelf_v22::MAX_PRICE),
            ));
        }
    }
    let byte = fp.address_byte;
    let map = st.runtimes.read().await;
    let Some(rt) = map.get(&byte) else {
        return Err((StatusCode::BAD_REQUEST, "lane offline".into()));
    };
    if rt.stopped_context.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "sale is paused — use Resume fill or Continue fill with the original transaction, not a new authorization".into(),
        ));
    }
    let lifted_nozzle = if matches!(rt.state.status, FpStatus::NozzleUp) {
        rt.state.nozzle_index
    } else {
        None
    };
    let Some(lifted_nozzle) = lifted_nozzle else {
        return Err((
            StatusCode::BAD_REQUEST,
            "reactive authorize requires NOZZLE_UP (lift nozzle first)".into(),
        ));
    };
    let nozzle_index = cmd.nozzle_index.unwrap_or(lifted_nozzle);
    if nozzle_index != lifted_nozzle {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "requested nozzle {} but lifted nozzle is {}",
                nozzle_index, lifted_nozzle
            ),
        ));
    }
    if !fp
        .nozzles
        .iter()
        .any(|n| n.index == nozzle_index && n.active)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("nozzle {} not active on {}", nozzle_index, cmd.fp_id),
        ));
    }
    let price = cmd
        .price_override
        .or_else(|| rt.nozzle_prices.get(&nozzle_index).copied())
        .or_else(|| price_from_cfg(&st, byte, nozzle_index))
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "could not resolve price for nozzle".into(),
            )
        })?;
    drop(map);
    if is_shelf {
        let cfg = st.cfg.read().await;
        let unit = fp
            .nozzles
            .iter()
            .find(|n| n.index == nozzle_index)
            .and_then(|n| cfg.product(n.product_id))
            .map(|p| p.unit.as_str())
            .unwrap_or("m³");
        validate_shelf_minimum(&cmd.preset, price, unit)?;
    }
    if st.cfg.read().await.connection.protocol == Protocol::Azt20 {
        crate::engine::validate_azt_order(&cmd.preset, price)
            .map_err(|reason| (StatusCode::BAD_REQUEST, reason.to_owned()))?;
    }
    st.commands
        .send(DispatchCommand::Authorize {
            byte,
            price,
            preset: cmd.preset.clone(),
        })
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn preauthorize(
    State(st): State<AppState>,
    Path(fp_id): Path<String>,
    Json(cmd): Json<AuthorizeCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if cmd.fp_id != fp_id {
        return Err((
            StatusCode::BAD_REQUEST,
            "fp_id in body must match path".into(),
        ));
    }
    let fp = fp_config(&st, &fp_id).await?;
    validate_preset(&cmd.preset)?;
    let is_shelf = st.cfg.read().await.connection.protocol == Protocol::ShelfV22;
    if is_shelf {
        validate_shelf_preset(&cmd.preset)?;
    }
    if let Some(p) = cmd.price_override {
        if p == 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                "price_override must be greater than zero".into(),
            ));
        }
        if is_shelf && p > shelf_v22::MAX_PRICE {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("SHELF V2.2 price must not exceed {}", shelf_v22::MAX_PRICE),
            ));
        }
    }
    let byte = fp.address_byte;
    let is_azt = {
        let cfg = st.cfg.read().await;
        cfg.connection.protocol == Protocol::Azt20
    };
    let (nozzle_index, route_as_reactive) = {
        let map = st.runtimes.read().await;
        let Some(rt) = map.get(&byte) else {
            return Err((StatusCode::BAD_REQUEST, "lane offline".into()));
        };
        if rt.stopped_context.is_some() {
            return Err((
                StatusCode::BAD_REQUEST,
                "sale is paused — use Resume fill or Continue fill, not a new pre-authorization"
                    .into(),
            ));
        }
        let lifted_nozzle = if matches!(rt.state.status, FpStatus::NozzleUp) {
            rt.state.nozzle_index
        } else {
            None
        };
        if lifted_nozzle.is_some() && is_azt {
            return Err((
                StatusCode::BAD_REQUEST,
                "AZT requires pre-authorization while the nozzle is holstered; put the nozzle down, pre-authorize, then lift the nozzle".into(),
            ));
        }
        let nozzle_index = if lifted_nozzle.is_some() {
            cmd.nozzle_index.ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "nozzle was lifted while pre-authorizing; selected nozzle is required".into(),
                )
            })?
        } else {
            cmd.nozzle_index
                .or_else(|| fp.active_nozzles().first().map(|n| n.index))
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "no active nozzle for position".into(),
                    )
                })?
        };
        if !fp
            .nozzles
            .iter()
            .any(|n| n.index == nozzle_index && n.active)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("nozzle {} not active on {}", nozzle_index, fp_id),
            ));
        }
        if let Some(lifted_nozzle) = lifted_nozzle {
            if nozzle_index != lifted_nozzle {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "pre-authorize requested nozzle {} but lifted nozzle is {}",
                        nozzle_index, lifted_nozzle
                    ),
                ));
            }
            (nozzle_index, true)
        } else if matches!(rt.state.status, FpStatus::Idle) {
            (nozzle_index, false)
        } else {
            return Err((
                StatusCode::BAD_REQUEST,
                "pre-authorize requires IDLE — nozzle must be holstered before authorizing".into(),
            ));
        }
    };
    let price = {
        let map = st.runtimes.read().await;
        cmd.price_override
            .or_else(|| {
                map.get(&byte)
                    .and_then(|r| r.nozzle_prices.get(&nozzle_index).copied())
            })
            .or_else(|| price_from_cfg(&st, byte, nozzle_index))
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "could not resolve price for nozzle".into(),
                )
            })?
    };
    if is_shelf {
        let cfg = st.cfg.read().await;
        let unit = fp
            .nozzles
            .iter()
            .find(|n| n.index == nozzle_index)
            .and_then(|n| cfg.product(n.product_id))
            .map(|p| p.unit.as_str())
            .unwrap_or("m³");
        validate_shelf_minimum(&cmd.preset, price, unit)?;
    }
    if st.cfg.read().await.connection.protocol == Protocol::Azt20 {
        crate::engine::validate_azt_order(&cmd.preset, price)
            .map_err(|reason| (StatusCode::BAD_REQUEST, reason.to_owned()))?;
    }
    let command = if route_as_reactive {
        DispatchCommand::Authorize {
            byte,
            price,
            preset: cmd.preset.clone(),
        }
    } else {
        DispatchCommand::Preauthorize {
            byte,
            price,
            preset: cmd.preset.clone(),
            nozzle_index,
        }
    };
    st.commands
        .send(command)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn cancel_preauth(
    State(st): State<AppState>,
    Path(fp_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let fp = fp_config(&st, &fp_id).await?;
    let byte = fp.address_byte;
    // Idempotent: if the preauth was already cleared (e.g. auto-cancelled by a
    // nozzle mismatch or timeout), the lane is already in the desired state — return
    // ok rather than a confusing 400 to the operator who just pressed Cancel.
    let is_shelf = st.cfg.read().await.connection.protocol == Protocol::ShelfV22;
    let cancellable = {
        let mut map = st.runtimes.write().await;
        map.get_mut(&byte).is_some_and(|r| {
            if is_shelf {
                r.request_shelf_cancel()
            } else {
                r.has_cancellable_preauth()
            }
        })
    };
    if cancellable {
        st.commands
            .send(DispatchCommand::CancelPreauth { byte })
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn close_stopped_tx(
    State(st): State<AppState>,
    Path(fp_id): Path<String>,
    Json(cmd): Json<CloseStoppedTxCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let fp = fp_config(&st, &fp_id).await?;
    let byte = fp.address_byte;
    {
        let mut map = st.runtimes.write().await;
        let Some(rt) = map.get_mut(&byte) else {
            return Err((StatusCode::BAD_REQUEST, "lane offline".into()));
        };
        ensure_stopped_context(rt, &fp_id, &cmd.stopped_tx_id, &st.pool)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        rt.close_stopped(&cmd.stopped_tx_id)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    let updated = queries::finalize_stopped_transaction(&st.pool, &cmd.stopped_tx_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !updated {
        return Err((
            StatusCode::BAD_REQUEST,
            "transaction not found or not in STOPPED status".into(),
        ));
    }
    // Emit fp.done so the UI shows the dispensed amount and populates lastSale for "oxirgi quyish".
    // Must be sent before fp.status so holdDoneUntil prevents the IDLE status from clearing the DONE display.
    if let Ok(Some(tx)) = queries::get_transaction(&st.pool, &cmd.stopped_tx_id).await {
        // finalize_stopped_transaction bypasses persist_closed_transaction (the normal
        // enqueue funnel), so enqueue here — otherwise operator-closed stopped sales
        // never reach the backend.
        queries::enqueue_tx(&st.pool, &tx).await;
        let _ = st.events.send(WsEvent::Done(tx));
    }
    let states: Vec<FpState> = {
        let map = st.runtimes.read().await;
        map.values().map(|r| r.state.clone()).collect()
    };
    for s in states {
        let _ = st.events.send(WsEvent::Status(s));
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn stop(
    State(st): State<AppState>,
    Json(cmd): Json<StopCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let fp = fp_config(&st, &cmd.fp_id).await?;
    let byte = fp.address_byte;
    if st.cfg.read().await.connection.protocol == Protocol::ShelfV22 {
        if let Some(rt) = st.runtimes.write().await.get_mut(&byte) {
            rt.request_shelf_cancel();
        }
    }
    st.commands
        .send(DispatchCommand::Stop { byte })
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn emergency_stop(
    st: State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if st.cfg.read().await.connection.protocol == Protocol::ShelfV22 {
        for rt in st.runtimes.write().await.values_mut() {
            rt.request_shelf_cancel();
        }
    }
    st.commands
        .send(DispatchCommand::EStop)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn estop_alias(
    st: State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    emergency_stop(st).await
}

/// Operator finished reviewing a completed sale — idle the lane for the next customer.
pub async fn dismiss_lane(
    State(st): State<AppState>,
    Path(fp_id): Path<String>,
) -> Result<Json<FpState>, (StatusCode, String)> {
    let fp = fp_config(&st, &fp_id).await?;
    st.commands
        .send(DispatchCommand::ResetLane {
            byte: fp.address_byte,
        })
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    let map = st.runtimes.read().await;
    let snap = map
        .get(&fp.address_byte)
        .map(|r| r.snapshot_state())
        .ok_or((StatusCode::BAD_REQUEST, "lane offline".into()))?;
    Ok(Json(snap))
}

/// Clear all lane runtimes to idle (after E-stop or stuck state). Does not write transaction rows.
pub async fn reset_all(
    st: State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    st.commands
        .send(DispatchCommand::ResetAll)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Re-read pump lifetime totalizers on demand (operator opened the totalizer view).
pub async fn refresh_totals(
    st: State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    st.commands
        .send(DispatchCommand::RefreshTotals)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn update_prices(
    State(st): State<AppState>,
    Json(cmd): Json<UpdateAllPricesCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if st.cfg.read().await.connection.protocol == Protocol::Azt20 {
        for update in &cmd.updates {
            crate::engine::validate_azt_price(update.price)
                .map_err(|reason| (StatusCode::BAD_REQUEST, reason.to_owned()))?;
        }
    }
    let n = cmd.updates.len();
    st.commands
        .send(DispatchCommand::UpdatePrices {
            updates: cmd.updates,
            changed_by: "operator_api".into(),
        })
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "updated": n })))
}

#[derive(serde::Deserialize)]
pub struct TxQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub fp_id: Option<String>,
    pub shift_id: Option<String>,
    /// Comma-separated status values, e.g. "COMPLETED,CONTINUED_FROM". Empty = all.
    pub statuses: Option<String>,
    pub from_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

pub async fn get_transactions(
    State(st): State<AppState>,
    Query(q): Query<TxQuery>,
) -> Result<Json<Vec<Transaction>>, (StatusCode, String)> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    let statuses_raw = q.statuses.as_deref().unwrap_or("");
    let status_vec: Vec<&str> = statuses_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let rows = queries::list_transactions(
        &st.pool,
        limit,
        offset,
        q.fp_id.as_deref(),
        q.shift_id.as_deref(),
        &status_vec,
        q.from_ms,
        q.until_ms,
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

pub async fn get_transactions_summary(
    State(st): State<AppState>,
    Query(q): Query<TxQuery>,
) -> Result<Json<TxSummary>, (StatusCode, String)> {
    let statuses_raw = q.statuses.as_deref().unwrap_or("");
    let status_vec: Vec<&str> = statuses_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let summary = queries::summarize_transactions(
        &st.pool,
        q.fp_id.as_deref(),
        q.shift_id.as_deref(),
        &status_vec,
        q.from_ms,
        q.until_ms,
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(summary))
}

pub async fn get_transaction(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Transaction>, StatusCode> {
    let row = queries::get_transaction(&st.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    row.map(Json).ok_or(StatusCode::NOT_FOUND)
}

// ── Sync status + config endpoints ───────────────────────────────────────────

pub async fn get_sync_status(State(st): State<AppState>) -> Json<crate::sync::SyncStatus> {
    Json(st.sync_status.lock().await.clone())
}

#[derive(serde::Deserialize)]
pub struct UpdateSyncConfigBody {
    pub enabled: Option<bool>,
    pub backend_url: Option<String>,
    pub api_key: Option<String>,
    pub retry_interval_secs: Option<u64>,
    pub batch_size: Option<usize>,
    pub max_retries: Option<u32>,
    pub price_pull_interval_hours: Option<u64>,
    pub price_pull_enabled: Option<bool>,
}

pub async fn update_sync_config(
    State(st): State<AppState>,
    Json(body): Json<UpdateSyncConfigBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    {
        let mut cfg = st.cfg.write().await;
        if let Some(v) = body.enabled {
            cfg.sync.enabled = v;
        }
        if let Some(v) = body.backend_url {
            cfg.sync.backend_url = v;
        }
        if let Some(v) = body.api_key {
            cfg.sync.api_key = v;
        }
        if let Some(v) = body.retry_interval_secs {
            cfg.sync.retry_interval_secs = v;
        }
        if let Some(v) = body.batch_size {
            cfg.sync.batch_size = v;
        }
        if let Some(v) = body.max_retries {
            cfg.sync.max_retries = v;
        }
        if let Some(v) = body.price_pull_interval_hours {
            cfg.sync.price_pull_interval_hours = v;
        }
        if let Some(v) = body.price_pull_enabled {
            cfg.sync.price_pull_enabled = v;
        }

        crate::config::save(&cfg, &st.config_path)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ── ATG config ────────────────────────────────────────────────────────────────

async fn get_atg_config(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    admin::require_admin(&st, &headers).await?;
    let cfg = st.cfg.read().await;
    let atg = cfg.atg.clone().unwrap_or_default();
    let mut result = serde_json::to_value(&atg).expect("ATG config serializes");
    result["enabled"] = serde_json::json!(cfg.atg.as_ref().is_some_and(|a| a.enabled));
    result["tanks"] = serde_json::json!(cfg.tanks);
    result["auth"] = atg
        .auth
        .as_ref()
        .map(|a| {
            serde_json::json!({
                "username":a.username,"login_url":a.login_url,
                "api_token_set":!a.api_token.is_empty(),"password_set":!a.password.is_empty()
            })
        })
        .unwrap_or(serde_json::Value::Null);
    result["environment_overrides"] = serde_json::json!([
        "API_URL",
        "API_TOKEN",
        "AUTH_USERNAME",
        "AUTH_PASSWORD",
        "AUTH_LOGIN_URL"
    ]
    .into_iter()
    .filter(|key| std::env::var(key).is_ok_and(|v| !v.trim().is_empty()))
    .collect::<Vec<_>>());
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM atg_outbox")
        .fetch_one(&st.pool)
        .await
        .unwrap_or(0);
    result["pending_exports"] = serde_json::json!(pending);
    result["export_error"]=serde_json::json!(sqlx::query_scalar::<_,Option<String>>("SELECT last_error FROM atg_outbox WHERE last_error IS NOT NULL ORDER BY created_at LIMIT 1")
        .fetch_optional(&st.pool).await.ok().flatten().flatten());
    Ok(Json(result))
}

async fn update_atg_config(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    admin::require_admin(&st, &headers).await?;
    let bad = |e: String| (StatusCode::BAD_REQUEST, e);
    let mut cfg = st.cfg.write().await;
    let mut snapshot = cfg.clone();
    if let Some(tanks) = body.get("tanks") {
        snapshot.tanks = serde_json::from_value(tanks.clone()).map_err(|e| bad(e.to_string()))?;
    }
    {
        let mut value = serde_json::to_value(snapshot.atg.clone().unwrap_or_default())
            .map_err(|e| bad(e.to_string()))?;
        for key in [
            "enabled",
            "export_enabled",
            "poll_interval_secs",
            "modbus_timeout_secs",
            "stale_after_secs",
            "api_url",
            "branches",
        ] {
            if let Some(v) = body.get(key) {
                value[key] = v.clone();
            }
        }
        if let Some(auth) = body.get("auth") {
            if auth.is_null() {
                value["auth"] = serde_json::Value::Null;
            } else {
                if value["auth"].is_null() {
                    value["auth"] = serde_json::json!({});
                }
                for key in ["username", "password", "login_url", "api_token"] {
                    if let Some(v) = auth.get(key) {
                        value["auth"][key] = v.clone();
                    }
                }
            }
        }
        snapshot.atg = Some(serde_json::from_value(value).map_err(|e| bad(e.to_string()))?);
    }
    snapshot
        .normalize_tank_ids()
        .map_err(|e| bad(e.to_string()))?;
    snapshot.validate().map_err(|e| bad(e.to_string()))?;
    crate::config::save(&snapshot, &st.config_path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    *cfg = snapshot;
    st.tank_levels.write().await.clear();
    let tanks = atg::snapshots(&cfg, &HashMap::new(), chrono::Utc::now().timestamp_millis());
    let _ = st.events.send(WsEvent::TankUpdated { tanks });
    Ok(Json(serde_json::json!({"ok":true})))
}

// ── ATG network discovery ─────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct DiscoverQuery {
    word_order: Option<site_config::AtgWordOrder>,
    height_unit: Option<site_config::AtgHeightUnit>,
    host: Option<String>,
    branch_id: Option<u32>,
    subnet: Option<String>,
    /// Modbus TCP port to probe. Defaults to first configured ATG branch or 6400.
    port: Option<u16>,
    /// Connect timeout per host in milliseconds. Defaults to 600.
    timeout_ms: Option<u64>,
    /// Modbus unit id to use when decoding discovered tanks.
    unit_id: Option<u8>,
    /// First holding register in human/vendor numbering.
    start_register: Option<u16>,
    /// Register numbering base, usually 0 or 1.
    address_base: Option<u16>,
    /// Number of 16-bit registers to read.
    register_count: Option<u16>,
}

fn local_ipv4() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

#[derive(serde::Serialize)]
struct DiscoverResult {
    subnet: String,
    port: u16,
    found: Vec<String>,
    devices: Vec<DiscoveredAtgDevice>,
}

#[derive(serde::Serialize)]
struct DiscoveredAtgDevice {
    host: String,
    tanks: Vec<atg::DiscoveredTankSlot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn atg_discover(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<DiscoverQuery>,
) -> Result<Json<DiscoverResult>, (StatusCode, String)> {
    admin::require_admin(&st, &headers).await?;
    let local = local_ipv4();
    let subnet = if let Some(subnet) = params.subnet.as_ref() {
        let prefix = subnet.trim_end_matches(".0/24");
        let ip = format!("{prefix}.1")
            .parse::<std::net::Ipv4Addr>()
            .map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "Subnet must be an IPv4 /24 prefix".into(),
                )
            })?;
        let o = ip.octets();
        format!("{}.{}.{}", o[0], o[1], o[2])
    } else if let Some(ip) = local {
        let o = ip.octets();
        format!("{}.{}.{}", o[0], o[1], o[2])
    } else if params.host.is_some() {
        String::new()
    } else {
        return Err((
            StatusCode::BAD_REQUEST,
            "Specify a host or subnet when no default network route is available".into(),
        ));
    };
    let (configured, configured_host) = {
        let cfg = st.cfg.read().await;
        match cfg.atg.as_ref().and_then(|atg| {
            atg.branches
                .iter()
                .find(|b| params.branch_id.is_none_or(|id| b.id == id))
                .map(|branch| {
                    (
                        (
                            branch.port,
                            branch.unit_id,
                            branch.start_register,
                            branch.address_base,
                            branch.register_count,
                            atg.modbus_timeout_secs,
                        ),
                        branch.host.clone(),
                    )
                })
        }) {
            Some((cfg, host)) => (Some(cfg), Some(host)),
            None => (None, None),
        }
    };
    let port = params
        .port
        .or_else(|| configured.map(|c| c.0))
        .unwrap_or(502);
    let unit_id = params
        .unit_id
        .or_else(|| configured.map(|c| c.1))
        .unwrap_or(1);
    let start_register = params
        .start_register
        .or_else(|| configured.map(|c| c.2))
        .unwrap_or(1000);
    let address_base = params
        .address_base
        .or_else(|| configured.map(|c| c.3))
        .unwrap_or(1);
    let register_count = params
        .register_count
        .or_else(|| configured.map(|c| c.4))
        .unwrap_or(12);
    if port == 0
        || address_base > 1
        || start_register < address_base
        || register_count == 0
        || register_count % 12 != 0
        || u32::from(start_register - address_base) + u32::from(register_count) > 65536
        || params
            .timeout_ms
            .is_some_and(|v| !(100..=10000).contains(&v))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid ATG discovery register window or timeout".into(),
        ));
    }
    let scan_timeout = Duration::from_millis(params.timeout_ms.unwrap_or(600));
    let probe_timeout = configured
        .map(|c| Duration::from_secs_f64(c.5.max(0.1)))
        .unwrap_or(scan_timeout);

    // If the configured branch host is on a different subnet than the local default-route
    // interface, include that subnet in the scan. This is the common case when the server
    // routes internet traffic via a VPN/WAN interface but the ATG device is on a local LAN.
    let extra_subnet: Option<String> = configured_host
        .as_deref()
        .and_then(|h| h.parse::<std::net::Ipv4Addr>().ok())
        .map(|ip| {
            let o = ip.octets();
            format!("{}.{}.{}", o[0], o[1], o[2])
        })
        .filter(|s| s != &subnet);

    let subnets_to_scan: Vec<String> = std::iter::once(subnet.clone())
        .chain(extra_subnet)
        .collect();

    let mut handles = Vec::with_capacity(subnets_to_scan.len() * 254);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(32));
    for sn in subnets_to_scan.iter().filter(|_| params.host.is_none()) {
        for host in 1u8..=254 {
            let addr = format!("{}.{}:{}", sn, host, port);
            let sn_clone = sn.clone();
            let semaphore = semaphore.clone();
            handles.push(tokio::spawn(async move {
                let _permit = semaphore.acquire_owned().await.ok()?;
                match tokio::time::timeout(scan_timeout, tokio::net::TcpStream::connect(&addr))
                    .await
                {
                    Ok(Ok(_)) => Some(format!("{}.{}", sn_clone, host)),
                    _ => None,
                }
            }));
        }
    }

    let mut found: Vec<String> = params.host.into_iter().collect();
    for h in handles {
        if let Ok(Some(ip)) = h.await {
            found.push(ip);
        }
    }
    found.sort();
    found.dedup();

    let template:site_config::AtgBranch=serde_json::from_value(serde_json::json!({
        "id":0,"host":"probe","port":port,"unit_id":unit_id,"start_register":start_register,
        "address_base":address_base,"register_count":register_count,"slots":[],
        "word_order":params.word_order.unwrap_or_default(),"height_unit":params.height_unit.unwrap_or_default()
    })).map_err(|e|(StatusCode::BAD_REQUEST,e.to_string()))?;
    let mut probe_handles = Vec::new();
    for host in &found {
        let host = host.clone();
        let mut branch = template.clone();
        branch.host = host.clone();
        let semaphore = semaphore.clone();
        probe_handles.push(tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            match atg::discover_branch(&branch, probe_timeout).await {
                Ok(tanks) => DiscoveredAtgDevice {
                    host,
                    tanks,
                    error: None,
                },
                Err(e) => DiscoveredAtgDevice {
                    host,
                    tanks: vec![],
                    error: Some(e.to_string()),
                },
            }
        }));
    }

    let mut devices = Vec::with_capacity(probe_handles.len());
    for h in probe_handles {
        if let Ok(device) = h.await {
            devices.push(device);
        }
    }
    devices.sort_by(|a, b| a.host.cmp(&b.host));
    found = devices
        .iter()
        .filter(|d| d.error.is_none())
        .map(|d| d.host.clone())
        .collect();

    Ok(Json(DiscoverResult {
        subnet,
        port,
        found,
        devices,
    }))
}
