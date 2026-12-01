use super::*;
use crate::shifts::ShiftCoordinator;
use std::time::Instant;
use tokio::sync::{broadcast, mpsc, RwLock};
use types::{FpStatus, PumpLayoutEntry};

struct Harness {
    state: AppState,
    headers: HeaderMap,
    commands: mpsc::Receiver<DispatchCommand>,
    path: std::path::PathBuf,
}

impl Harness {
    async fn new() -> Self {
        let mut cfg: SiteConfig =
            serde_json::from_str(include_str!("../../site.mock.json")).unwrap();
        cfg.fueling_positions.truncate(2);
        let path = std::env::temp_dir().join(format!("pump-layout-{}.json", uuid::Uuid::new_v4()));
        config::save(&cfg, &path).unwrap();
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let (commands, receiver) = mpsc::channel(8);
        let sessions = crate::admin::AdminSessions::new();
        let (token, _) = sessions.create("test-admin").await;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let state = AppState {
            cfg: Arc::new(RwLock::new(cfg.clone())),
            config_path: path.clone(),
            runtimes: Arc::new(RwLock::new(crate::engine::initial_runtimes(&cfg))),
            events: broadcast::channel(16).0,
            commands,
            shifts: Arc::new(ShiftCoordinator::new(pool.clone(), Arc::new(cfg.clone()))),
            pool,
            admin_sessions: sessions,
            started: Instant::now(),
            sync_status: crate::sync::new_status(&cfg.sync),
            tank_levels: Default::default(),
        };
        Self {
            state,
            headers,
            commands: receiver,
            path,
        }
    }

    async fn command(&self) -> SavePumpLayoutCmd {
        SavePumpLayoutCmd {
            positions: self
                .state
                .cfg
                .read()
                .await
                .fueling_positions
                .iter()
                .rev()
                .map(|fp| PumpLayoutEntry {
                    fp_id: fp.id.clone(),
                    label: format!("Entrance {}", fp.id),
                })
                .collect(),
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[tokio::test]
async fn pump_layout_persists_and_updates_labels_without_resetting_active_sale() {
    let mut h = Harness::new().await;
    let before = h.state.cfg.read().await.clone();
    let fp = &before.fueling_positions[0];
    {
        let mut runtimes = h.state.runtimes.write().await;
        let rt = runtimes.get_mut(&fp.address_byte).unwrap();
        rt.start_delivery_from_pre_auth(fp, &before);
        rt.current_tx.as_mut().unwrap().id = "sale-in-progress".into();
        rt.state.status = FpStatus::Delivering;
        rt.state.volume = 12.34;
        rt.state.amount = 143144;
        rt.last_preset = Preset::Volume(20.0);
    }
    let Json(snapshot) = admin_save_pump_layout(
        State(h.state.clone()),
        h.headers.clone(),
        Json(h.command().await),
    )
    .await
    .unwrap();
    assert_eq!(snapshot.positions[0].fp_id, before.fueling_positions[1].id);
    assert_eq!(snapshot.positions[1].label, format!("Entrance {}", fp.id));
    let (disk, _) = config::load(Some(h.path.clone())).unwrap();
    assert_eq!(disk.active_addresses(), before.active_addresses());
    assert_eq!(
        disk.ui.pump_order,
        snapshot
            .positions
            .iter()
            .map(|fp| fp.fp_id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        disk.position_by_id(&fp.id).unwrap().label,
        format!("Entrance {}", fp.id)
    );
    assert_eq!(
        serde_json::to_value(&disk.fueling_positions[0].nozzles).unwrap(),
        serde_json::to_value(&fp.nozzles).unwrap()
    );
    let runtimes = h.state.runtimes.read().await;
    let rt = &runtimes[&fp.address_byte];
    assert_eq!(rt.state.status, FpStatus::Delivering);
    assert_eq!((rt.state.volume, rt.state.amount), (12.34, 143144));
    assert_eq!(rt.current_tx.as_ref().unwrap().id, "sale-in-progress");
    assert_eq!(rt.state.label, format!("Entrance {}", fp.id));
    assert!(matches!(rt.last_preset, Preset::Volume(20.0)));
    let DispatchCommand::ReloadConfig { cfg } = h.commands.try_recv().unwrap() else {
        panic!("expected config reload")
    };
    assert_eq!(cfg.active_addresses(), before.active_addresses());
    assert_eq!(
        catalog_from_db(&disk, disk.products.clone(), HashMap::new()).positions[0].fp_id,
        snapshot.positions[0].fp_id
    );
}

#[tokio::test]
async fn pump_layout_requires_admin_and_rejects_invalid_lists_without_writes() {
    let mut h = Harness::new().await;
    let original = std::fs::read(&h.path).unwrap();
    let err = admin_save_pump_layout(
        State(h.state.clone()),
        HeaderMap::new(),
        Json(h.command().await),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::UNAUTHORIZED);
    let mut invalid = h.command().await;
    invalid.positions[1].label = "   ".into();
    let err = admin_save_pump_layout(State(h.state.clone()), h.headers.clone(), Json(invalid))
        .await
        .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&h.path).unwrap(), original);
    assert!(h.state.cfg.read().await.ui.pump_order.is_empty());
    assert!(h.commands.try_recv().is_err());
}

#[tokio::test]
async fn pump_layout_failed_save_keeps_previous_config_and_runtime_names() {
    let mut h = Harness::new().await;
    let original = serde_json::to_value(&*h.state.cfg.read().await).unwrap();
    let names: Vec<_> = h
        .state
        .runtimes
        .read()
        .await
        .values()
        .map(|r| r.state.label.clone())
        .collect();
    // A directory cannot be opened as the config file, on Linux or Windows.
    h.state.config_path = std::env::temp_dir();
    assert!(admin_save_pump_layout(
        State(h.state.clone()),
        h.headers.clone(),
        Json(h.command().await)
    )
    .await
    .is_err());
    assert_eq!(
        serde_json::to_value(&*h.state.cfg.read().await).unwrap(),
        original
    );
    assert_eq!(
        h.state
            .runtimes
            .read()
            .await
            .values()
            .map(|r| r.state.label.clone())
            .collect::<Vec<_>>(),
        names
    );
    assert!(h.commands.try_recv().is_err());
}
