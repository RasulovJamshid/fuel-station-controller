//! Admin API — bearer token auth, price and station configuration.

#[cfg(test)]
#[path = "admin_pump_layout_tests.rs"]
mod pump_layout_tests;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use site_config::{NozzleConfig, ProductConfig, ShiftMode, SiteConfig};
use std::collections::HashMap;
use std::sync::Arc;
use types::{
    AdminApplyPricesCmd, AdminAuthCmd, AdminAuthResponse, AdminCatalog, AdminChangePinCmd,
    AdminConfigEntry, AdminNozzleInput, AdminNozzleRow, AdminPositionCatalog, AdminPriceEntry,
    AdminSetConfigCmd, AdminSettingsSnapshot, AdminShiftScheduleCmd, AdminUpdateOperatorCmd,
    CreateOperatorCmd, Operator, Preset, PriceChange, ProductSnapshot, SavePositionNozzlesCmd,
    SaveProductsCmd, SavePumpLayoutCmd, UpdateAllPricesCmd, UpdatePriceCmd,
};

use super::routes::AppState;
use crate::admin;
use crate::config;
use crate::db::{admin_queries, shift_queries};
use crate::engine::DispatchCommand;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/auth", post(admin_auth))
        .route(
            "/admin/prices",
            get(admin_get_prices).post(admin_post_prices),
        )
        .route("/admin/prices/apply-now", post(admin_apply_prices_now))
        .route("/admin/prices/history", get(admin_price_history))
        .route(
            "/admin/operators",
            get(admin_list_operators).post(admin_create_operator),
        )
        .route(
            "/admin/operators/:id",
            // Retain the old DELETE endpoint as a deactivation alias for older desktops.
            post(admin_update_operator).delete(admin_deactivate_operator),
        )
        .route(
            "/admin/config",
            get(admin_list_config).post(admin_set_config),
        )
        .route(
            "/admin/settings",
            get(admin_get_settings).post(admin_post_settings),
        )
        .route("/admin/shift-schedule", post(admin_shift_schedule))
        .route("/admin/catalog", get(admin_get_catalog))
        .route("/admin/pump-layout", post(admin_save_pump_layout))
        .route("/admin/products", post(admin_save_products))
        .route(
            "/admin/positions/:fp_id/nozzles",
            post(admin_save_position_nozzles),
        )
        .route("/admin/change-pin", post(admin_change_pin))
}

/// Build catalog from DB-loaded products/nozzles, using cfg only for FP metadata (label, address, active).
fn catalog_from_db(
    cfg: &SiteConfig,
    products: Vec<ProductConfig>,
    nozzles_map: HashMap<String, Vec<NozzleConfig>>,
) -> AdminCatalog {
    let product_lookup: HashMap<u8, &ProductConfig> = products.iter().map(|p| (p.id, p)).collect();
    let product_snapshots: Vec<ProductSnapshot> = products
        .iter()
        .map(|p| ProductSnapshot {
            id: p.id,
            name: p.name.clone(),
            color: p.color.clone(),
            unit: p.unit.clone(),
        })
        .collect();
    let positions: Vec<AdminPositionCatalog> = cfg
        .positions_in_display_order()
        .into_iter()
        .map(|fp| {
            // Prefer DB nozzles; fall back to cfg nozzles for FPs not yet in DB.
            let nozzles: Vec<AdminNozzleRow> = nozzles_map
                .get(&fp.id)
                .map(|ns| ns.as_slice())
                .unwrap_or(&fp.nozzles)
                .iter()
                .map(|n| AdminNozzleRow {
                    index: n.index,
                    product_id: n.product_id,
                    product_name: product_lookup
                        .get(&n.product_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "?".into()),
                    price: n.price,
                    active: n.active,
                    wayne_code: n.wayne_code,
                    wayne_product_code: n.wayne_product_code,
                })
                .collect();
            AdminPositionCatalog {
                fp_id: fp.id.clone(),
                label: fp.label.clone(),
                address_byte: fp.address_byte,
                active: fp.active,
                nozzles,
            }
        })
        .collect();
    AdminCatalog {
        products: product_snapshots,
        positions,
    }
}

/// Validate, write `site.*.json`, then replace in-memory config (avoids partial updates on I/O failure).
async fn persist_site_config(
    st: &AppState,
    snapshot: SiteConfig,
) -> Result<(), (StatusCode, String)> {
    persist_site_config_with_runtime_sync(st, snapshot, true).await
}

async fn persist_site_config_with_runtime_sync(
    st: &AppState,
    snapshot: SiteConfig,
    sync_runtime: bool,
) -> Result<(), (StatusCode, String)> {
    snapshot
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    // Pre-flight: verify the config file can actually be opened for writing by
    // this process (accounts for POSIX effective UID/GID, not just the mode bits).
    {
        match std::fs::OpenOptions::new()
            .write(true)
            .open(&st.config_path)
        {
            Ok(_) => {}                                                  // writable — proceed
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {} // new file, parent dir checked on write
            Err(e) => {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!(
                        "Config file is not writable ({}): {}. Run `chmod u+w {}` to allow editing.",
                        st.config_path.display(),
                        e,
                        st.config_path.display(),
                    ),
                ));
            }
        }
    }
    let config_path = st.config_path.clone();
    let snapshot_for_disk = snapshot.clone();
    if let Err(e) =
        tokio::task::spawn_blocking(move || config::save(&snapshot_for_disk, &config_path))
            .await
            .map_err(|e| internal(e))?
    {
        let msg = e.to_string();
        let code = if msg.contains("references unknown product_id")
            || msg.contains("cannot be empty")
            || msg.contains("Duplicate")
            || msg.contains("must be")
        {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        return Err((code, msg));
    }
    {
        let mut cfg = st.cfg.write().await;
        *cfg = snapshot;
    }
    if sync_runtime {
        sync_runtimes_from_cfg(st).await;
    }
    let snapshot = {
        let cfg = st.cfg.read().await;
        Arc::new(cfg.clone())
    };
    if let Err(e) = st
        .commands
        .send(DispatchCommand::ReloadConfig { cfg: snapshot })
        .await
    {
        tracing::warn!(?e, "poll-loop config reload skipped");
    }
    Ok(())
}

async fn sync_runtimes_from_cfg(st: &AppState) {
    let positions = {
        let cfg = st.cfg.read().await;
        cfg.fueling_positions
            .iter()
            .filter(|p| p.active)
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut map = st.runtimes.write().await;
    for fp in positions {
        if let Some(rt) = map.get_mut(&fp.address_byte) {
            rt.sync_nozzles_from_config(&fp);
            let _ = st.events.send(types::WsEvent::Status(rt.state.clone()));
        }
    }
}

pub async fn require_admin(st: &AppState, headers: &HeaderMap) -> Result<String, (StatusCode, String)> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing Authorization".into()))?;
    let token = auth
        .strip_prefix("Bearer ")
        .ok_or((StatusCode::UNAUTHORIZED, "expected Bearer token".into()))?;
    st.admin_sessions
        .validate(token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid or expired token".into()))
}

async fn admin_auth(
    State(st): State<AppState>,
    Json(cmd): Json<AdminAuthCmd>,
) -> Result<Json<AdminAuthResponse>, (StatusCode, String)> {
    if !admin::verify_admin_pin(&st.pool, &cmd.pin)
        .await
        .map_err(internal)?
    {
        return Err((StatusCode::UNAUTHORIZED, "invalid PIN".into()));
    }
    let must_change = admin::must_change_pin(&st.pool).await.map_err(internal)?;
    let (token, expires_in) = st.admin_sessions.create("admin").await;
    Ok(Json(AdminAuthResponse {
        token,
        expires_in,
        must_change_pin: must_change,
    }))
}

async fn admin_get_prices(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminPriceEntry>>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let cfg = st.cfg.read().await;
    Ok(Json(collect_price_entries(&cfg, &st).await))
}

async fn collect_price_entries(cfg: &SiteConfig, st: &AppState) -> Vec<AdminPriceEntry> {
    let runtimes = st.runtimes.read().await;
    let mut out = Vec::new();
    for fp in cfg.fueling_positions.iter().filter(|p| p.active) {
        for n in fp.nozzles.iter().filter(|n| n.active) {
            let price = runtimes
                .get(&fp.address_byte)
                .and_then(|rt| rt.nozzle_prices.get(&n.index).copied())
                .unwrap_or(n.price);
            let product_name = cfg
                .product(n.product_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            out.push(AdminPriceEntry {
                fp_id: fp.id.clone(),
                label: fp.label.clone(),
                nozzle_index: n.index,
                product_id: n.product_id,
                product_name,
                price,
            });
        }
    }
    out.sort_by(|a, b| {
        a.fp_id
            .cmp(&b.fp_id)
            .then(a.nozzle_index.cmp(&b.nozzle_index))
    });
    out
}

async fn admin_post_prices(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<UpdateAllPricesCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let who = require_admin(&st, &headers).await?;
    let n = apply_price_updates(&st, cmd.updates, &who).await?;
    Ok(Json(serde_json::json!({ "ok": true, "updated": n })))
}

/// Expand a product-level price into one update per active nozzle carrying it.
///
/// Scheduled changes are expressed per grade ("AI-92 goes to 12000 at 06:00"), while
/// the wire and price history work per nozzle, so the fan-out happens here.
pub async fn updates_for_product(st: &AppState, product_id: u8, price: u32) -> Vec<UpdatePriceCmd> {
    let cfg = st.cfg.read().await;
    cfg.fueling_positions
        .iter()
        .filter(|fp| fp.active)
        .flat_map(|fp| {
            fp.nozzles
                .iter()
                .filter(|n| n.active && n.product_id == product_id)
                .map(|n| UpdatePriceCmd {
                    fp_id: fp.id.clone(),
                    nozzle_index: n.index,
                    price,
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Validate, persist, push to the wire, and record price history for a batch of
/// nozzle price changes.
///
/// Shared by the admin endpoint and the scheduler so a future-dated change reaches
/// the pump, the DB, `price_history`, and the sync queue by exactly the same path as
/// a manual one.
pub async fn apply_price_updates(
    st: &AppState,
    requested: Vec<UpdatePriceCmd>,
    who: &str,
) -> Result<usize, (StatusCode, String)> {
    let who = who.to_string();
    let cmd = UpdateAllPricesCmd { updates: requested };

    struct ChangeRecord {
        fp_id: String,
        nozzle_index: u8,
        product_id: u8,
        product_name: String,
        old_price: u32,
        new_price: u32,
    }

    let mut updates = Vec::new();
    let mut db_records: Vec<ChangeRecord> = Vec::new();
    let cfg_snapshot = {
        let cfg = st.cfg.read().await;
        let mut snap = cfg.clone();
        for u in &cmd.updates {
            let (product_id, product_name) = {
                let fp = snap.position_by_id(&u.fp_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("unknown fp_id {}", u.fp_id),
                    )
                })?;
                if !fp
                    .nozzles
                    .iter()
                    .any(|n| n.index == u.nozzle_index && n.active)
                {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("nozzle {} not active on {}", u.nozzle_index, u.fp_id),
                    ));
                }
                if u.price == 0 {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "price must be greater than zero".into(),
                    ));
                }
                if snap.connection.protocol == site_config::Protocol::ShelfV22
                    && u.price > shelf_v22::MAX_PRICE
                {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!(
                            "SHELF V2.2 price {} exceeds the wire maximum {}",
                            u.price,
                            shelf_v22::MAX_PRICE
                        ),
                    ));
                }
                let product_id = fp
                    .nozzles
                    .iter()
                    .find(|n| n.index == u.nozzle_index)
                    .map(|n| n.product_id)
                    .unwrap_or(0);
                let product_name = snap
                    .product(product_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                (product_id, product_name)
            };
            let old = snap
                .set_nozzle_price(&u.fp_id, u.nozzle_index, u.price)
                .unwrap_or(0);
            if old != u.price {
                db_records.push(ChangeRecord {
                    fp_id: u.fp_id.clone(),
                    nozzle_index: u.nozzle_index,
                    product_id,
                    product_name,
                    old_price: old,
                    new_price: u.price,
                });
            }
            updates.push(u.clone());
        }
        snap
    };

    for c in &db_records {
        admin_queries::update_nozzle_price_in_db(
            &st.pool,
            &c.fp_id,
            c.nozzle_index,
            c.new_price,
            &who,
        )
        .await
        .map_err(internal)?;
    }

    persist_site_config_with_runtime_sync(st, cfg_snapshot, false).await?;

    let n = updates.len();
    if !updates.is_empty() {
        st.commands
            .send(DispatchCommand::UpdatePrices {
                updates,
                changed_by: who.clone(),
            })
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    }

    // Price history and outbound sync are non-critical; DB source-of-truth was updated above.
    if !db_records.is_empty() {
        let station_id = st.cfg.read().await.site.id.clone();
        for c in &db_records {
            if let Err(e) = admin_queries::insert_price_change(
                &st.pool,
                &c.fp_id,
                c.nozzle_index,
                c.product_id,
                &c.product_name,
                c.old_price,
                c.new_price,
                &who,
            )
            .await
            {
                tracing::warn!(?e, "price history insert failed");
            }
            // Enqueue for outbound sync so the backend learns about this price change.
            let now = chrono::Utc::now();
            let payload = serde_json::json!({
                "fp_id":        c.fp_id,
                "nozzle_index": c.nozzle_index,
                "product_id":   c.product_id,
                "product_name": c.product_name,
                "old_price":    c.old_price,
                "new_price":    c.new_price,
                "changed_at":   now.timestamp_millis(),
                "changed_by":   who,
            });
            let entity_id = format!(
                "{}/{}/{}/{}",
                station_id,
                c.fp_id,
                c.nozzle_index,
                now.timestamp_millis()
            );
            if let Err(e) =
                crate::sync::enqueue(&st.pool, "price_change", &entity_id, &payload).await
            {
                tracing::warn!(?e, "price_change sync enqueue failed");
            }
        }
    }
    Ok(n)
}

async fn admin_apply_prices_now(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<AdminApplyPricesCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let cfg = st.cfg.read().await;
    let fp = cfg
        .position_by_id(&cmd.fp_id)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("unknown fp_id {}", cmd.fp_id),
            )
        })?
        .clone();
    drop(cfg);
    let byte = fp.address_byte;
    let nozzle_index = fp
        .active_nozzles()
        .first()
        .map(|n| n.index)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "no active nozzle for position".into(),
            )
        })?;
    {
        let map = st.runtimes.read().await;
        let is_idle = map
            .get(&byte)
            .is_some_and(|r| matches!(r.state.status, types::FpStatus::Idle));
        if !is_idle {
            return Err((
                StatusCode::BAD_REQUEST,
                "apply-now requires IDLE (holstered nozzle)".into(),
            ));
        }
    }
    let cfg = st.cfg.read().await;
    let price = {
        let map = st.runtimes.read().await;
        map.get(&byte)
            .and_then(|r| r.nozzle_prices.get(&nozzle_index).copied())
            .or_else(|| cfg.price_for(byte, nozzle_index))
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "could not resolve price for nozzle".into(),
                )
            })?
    };
    st.commands
        .send(DispatchCommand::Preauthorize {
            byte,
            price,
            preset: Preset::Str("full".into()),
            nozzle_index,
        })
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<i64>,
}

async fn admin_price_history(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Vec<PriceChange>>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let rows = admin_queries::list_price_history(&st.pool, limit)
        .await
        .map_err(internal)?;
    Ok(Json(rows))
}

async fn admin_list_operators(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<Operator>>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let ops = shift_queries::list_operators(&st.pool)
        .await
        .map_err(internal)?;
    Ok(Json(ops))
}

async fn admin_create_operator(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<CreateOperatorCmd>,
) -> Result<Json<Operator>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let op = admin_queries::insert_operator(&st.pool, &cmd)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(op))
}

async fn admin_update_operator(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(cmd): Json<AdminUpdateOperatorCmd>,
) -> Result<Json<Operator>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let op = admin_queries::update_operator(&st.pool, &id, cmd.active, cmd.pin.as_deref())
        .await
        .map_err(internal)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "operator not found".into()))?;
    Ok(Json(op))
}

async fn admin_deactivate_operator(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let ok = admin_queries::deactivate_operator(&st.pool, &id)
        .await
        .map_err(internal)?;
    if !ok {
        return Err((StatusCode::NOT_FOUND, "operator not found".into()));
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn admin_list_config(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminConfigEntry>>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let rows = admin_queries::list_admin_config(&st.pool)
        .await
        .map_err(internal)?;
    Ok(Json(rows))
}

async fn admin_set_config(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<AdminSetConfigCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let who = require_admin(&st, &headers).await?;
    if cmd.key == "admin_pin_hash" || cmd.key == "admin_pin_must_change" {
        return Err((
            StatusCode::BAD_REQUEST,
            "use /admin/change-pin to update admin PIN".into(),
        ));
    }
    admin_queries::set_config_value(&st.pool, &cmd.key, &cmd.value, &who)
        .await
        .map_err(internal)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn admin_get_settings(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminSettingsSnapshot>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let cfg = st.cfg.read().await;
    Ok(Json(AdminSettingsSnapshot {
        polling_interval_ms: cfg.polling.interval_ms,
        polling_offline_threshold_polls: cfg.polling.offline_threshold_polls,
        preauth_timeout_seconds: cfg.ui.preauth_timeout_seconds,
        shifts_warn_before_end_minutes: cfg.shifts.warn_before_end_minutes,
        shift_mode: serde_json::to_value(&cfg.shifts.mode)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "manual".into()),
        shift_schedule: cfg
            .shifts
            .scheduled
            .iter()
            .map(|s| types::ShiftSlot {
                name: s.name.clone(),
                start: s.start.clone(),
                end: s.end.clone(),
            })
            .collect(),
    }))
}

#[derive(Deserialize)]
struct SettingsPost {
    polling_interval_ms: Option<u64>,
    polling_offline_threshold_polls: Option<u32>,
    preauth_timeout_seconds: Option<u64>,
    shifts_warn_before_end_minutes: Option<u32>,
}

async fn admin_post_settings(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SettingsPost>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let cfg_snapshot = {
        let cfg = st.cfg.read().await;
        let mut snap = cfg.clone();
        if let Some(v) = body.polling_interval_ms {
            snap.polling.interval_ms = v;
        }
        if let Some(v) = body.polling_offline_threshold_polls {
            snap.polling.offline_threshold_polls = v;
        }
        if let Some(v) = body.preauth_timeout_seconds {
            snap.ui.preauth_timeout_seconds = v;
        }
        if let Some(v) = body.shifts_warn_before_end_minutes {
            snap.shifts.warn_before_end_minutes = v;
        }
        snap
    };
    persist_site_config(&st, cfg_snapshot).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn admin_shift_schedule(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<AdminShiftScheduleCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let mode = match cmd.mode.to_lowercase().as_str() {
        "disabled" => ShiftMode::Disabled,
        "manual" => ShiftMode::Manual,
        "scheduled" => ShiftMode::Scheduled,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "mode must be disabled, manual, or scheduled".into(),
            ))
        }
    };
    let cfg_snapshot = {
        let cfg = st.cfg.read().await;
        let mut snap = cfg.clone();
        snap.shifts.mode = mode;
        snap.shifts.scheduled = cmd
            .scheduled
            .into_iter()
            .map(|s| site_config::ScheduledShift {
                name: s.name,
                start: s.start,
                end: s.end,
            })
            .collect();
        snap
    };
    persist_site_config(&st, cfg_snapshot).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn admin_get_catalog(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminCatalog>, (StatusCode, String)> {
    let _who = require_admin(&st, &headers).await?;
    let products = admin_queries::load_products_from_db(&st.pool)
        .await
        .map_err(internal)?;
    let nozzles_map = admin_queries::load_fp_nozzles_from_db(&st.pool)
        .await
        .map_err(internal)?;
    let cfg = st.cfg.read().await;
    Ok(Json(catalog_from_db(&cfg, products, nozzles_map)))
}

async fn admin_save_products(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<SaveProductsCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let who = require_admin(&st, &headers).await?;
    if cmd.products.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "at least one product is required".into(),
        ));
    }
    tracing::info!(
        count = cmd.products.len(),
        "admin_save_products: building list"
    );
    let mut products: Vec<ProductConfig> = Vec::new();
    let mut used_ids = std::collections::HashSet::new();
    {
        let cfg = st.cfg.read().await;
        let mut next_id = cfg.next_product_id();
        for p in cmd.products {
            let name = p.name.trim().to_string();
            if name.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "product name is required".into()));
            }
            let id = if let Some(id) = p.id {
                id
            } else {
                while used_ids.contains(&next_id) {
                    next_id = next_id.saturating_add(1);
                }
                let id = next_id;
                next_id = next_id.saturating_add(1);
                id
            };
            if !used_ids.insert(id) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("duplicate product id {id}"),
                ));
            }
            // Preserve existing UUID if provided; look up from current config by id; fall back to new.
            let uuid = p
                .uuid
                .filter(|u| !u.trim().is_empty())
                .or_else(|| {
                    let cfg = st.cfg.try_read().ok()?;
                    cfg.products
                        .iter()
                        .find(|ep| ep.id == id)
                        .map(|ep| ep.uuid.clone())
                })
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            products.push(ProductConfig {
                id,
                uuid,
                name,
                color: if p.color.trim().is_empty() {
                    "#888888".into()
                } else {
                    p.color.trim().to_string()
                },
                unit: if p.unit.trim().is_empty() {
                    "litre".into()
                } else {
                    p.unit.trim().to_string()
                },
            });
        }
    }
    let products_for_db = products.clone();
    let cfg_snapshot = {
        let cfg = st.cfg.read().await;
        let mut snap = cfg.clone();
        snap.replace_products(products)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        snap
    };
    tracing::info!("admin_save_products: persisting to DB");
    admin_queries::save_products_to_db(&st.pool, &products_for_db, &who)
        .await
        .map_err(|e| {
            tracing::error!(?e, "save_products_to_db failed");
            internal(e)
        })?;
    tracing::info!("admin_save_products: persisting to JSON");
    persist_site_config(&st, cfg_snapshot).await?;
    tracing::info!("admin_save_products: done");
    Ok(Json(serde_json::json!({ "ok": true })))
}

fn nozzles_from_input(
    inputs: Vec<AdminNozzleInput>,
    cfg: &SiteConfig,
) -> Result<Vec<NozzleConfig>, (StatusCode, String)> {
    if inputs.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "at least one nozzle is required".into(),
        ));
    }
    let mut indices = std::collections::HashSet::new();
    let mut out = Vec::new();
    for n in inputs {
        if n.index == 0 {
            return Err((StatusCode::BAD_REQUEST, "nozzle index must be >= 1".into()));
        }
        if !indices.insert(n.index) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("duplicate nozzle index {}", n.index),
            ));
        }
        if cfg.product(n.product_id).is_none() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("unknown product_id {}", n.product_id),
            ));
        }
        if n.active && n.price == 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("nozzle {} price must be > 0 when active", n.index),
            ));
        }
        out.push(NozzleConfig {
            index: n.index,
            product_id: n.product_id,
            price: n.price,
            active: n.active,
            // Protocol-specific bus addresses are not editable via this form;
            // the caller re-applies them from the existing JSON config.
            bluesky_hose_number: 0,
            azt_address: 0,
            shelf_address: 0,
            wayne_code: n.wayne_code,
            wayne_product_code: n.wayne_product_code,
        });
    }
    out.sort_by_key(|n| n.index);
    Ok(out)
}

async fn admin_save_pump_layout(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(cmd): Json<SavePumpLayoutCmd>,
) -> Result<Json<types::SiteSnapshot>, (StatusCode, String)> {
    let who = require_admin(&st, &headers).await?;
    let positions: Vec<_> = cmd
        .positions
        .into_iter()
        .map(|p| (p.fp_id, p.label))
        .collect();
    let mut snapshot = st.cfg.read().await.clone();
    snapshot
        .set_pump_layout(&positions)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    // A name/order edit must not reset nozzle state, live meters or a reservation.
    persist_site_config_with_runtime_sync(&st, snapshot, false).await?;
    {
        let cfg = st.cfg.read().await;
        let mut runtimes = st.runtimes.write().await;
        for fp in &cfg.fueling_positions {
            if let Some(rt) = runtimes.get_mut(&fp.address_byte) {
                rt.state.label = fp.label.clone();
                let _ = st.events.send(types::WsEvent::Status(rt.snapshot_state()));
            }
        }
    }
    tracing::info!(%who, "admin saved pump display order and names");
    Ok(super::routes::get_config(State(st)).await)
}

async fn admin_save_position_nozzles(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(fp_id): Path<String>,
    Json(cmd): Json<SavePositionNozzlesCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let who = require_admin(&st, &headers).await?;
    let nozzles = {
        let cfg = st.cfg.read().await;
        let Some(existing) = cfg.position_by_id(&fp_id) else {
            return Err((StatusCode::BAD_REQUEST, format!("unknown fp_id {fp_id}")));
        };
        let mut nozzles = nozzles_from_input(cmd.nozzles, &cfg)?;
        // Preserve protocol-specific RS-485 addresses (edited only in the site
        // config JSON) when the operator changes a price or product.
        for n in &mut nozzles {
            if let Some(e) = existing.nozzles.iter().find(|e| e.index == n.index) {
                n.bluesky_hose_number = e.bluesky_hose_number;
                n.azt_address = e.azt_address;
                n.shelf_address = e.shelf_address;
            }
        }
        nozzles
    };
    let nozzles_for_db = nozzles.clone();
    let cfg_snapshot = {
        let cfg = st.cfg.read().await;
        let mut snap = cfg.clone();
        snap.set_position_nozzles(&fp_id, nozzles)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        snap
    };
    admin_queries::save_fp_nozzles_to_db(&st.pool, &fp_id, &nozzles_for_db, &who)
        .await
        .map_err(internal)?;
    persist_site_config(&st, cfg_snapshot).await?;
    Ok(Json(serde_json::json!({ "ok": true, "fp_id": fp_id })))
}

async fn admin_change_pin(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(cmd): Json<AdminChangePinCmd>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let who = if let Some(t) = token {
        st.admin_sessions
            .validate(t)
            .await
            .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid token".into()))?
    } else {
        "admin".into()
    };
    if !admin::verify_admin_pin(&st.pool, &cmd.current_pin)
        .await
        .map_err(internal)?
    {
        return Err((StatusCode::UNAUTHORIZED, "invalid current PIN".into()));
    }
    admin::set_admin_pin(&st.pool, &cmd.new_pin, &who, true)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

fn internal(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
