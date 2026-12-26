//! Torrent motoru: librqbit oturumu, ekleme akışı (önce meta veri, sonra yalnızca izlenecek
//! dosyalar), durum özeti ve ayarlar.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use bytes::Bytes;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListOnlyResponse, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState,
};
use serde::{Deserialize, Serialize};

use crate::history::HistoryEntry;
use crate::media::{self, FileKind};
use crate::window_store::WindowStorageFactory;
use librqbit::storage::StorageFactoryExt;

/// Atmos taraması: başarısız taramalar arasındaki taban bekleme ve bir taramanın toplam süre sınırı.
const ATMOS_RETRY_GAP: Duration = Duration::from_secs(5);
const ATMOS_SCAN_TIMEOUT: Duration = Duration::from_secs(30);

/// Arayüz penceresine giden istekler (öne getir, tam ekran).
#[derive(Debug, Clone)]
pub enum UiEvent {
    Focus,
    Fullscreen(bool),
    /// Gömülü başlık çubuğundan gelen pencere komutu (min, max, close, drag, resize:<yön>).
    Window(String),
}

pub type UiNotify = Arc<dyn Fn(UiEvent) + Send + Sync>;

/// Depolama kipi. `Disk`: librqbit dosya sistemi arka ucu (masaüstü). `Window`: parça başına
/// dosya + kayan pencere tahliyesi (iOS), bkz. `window_store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    Disk,
    Window,
}

/// Motor yapılandırması (platform tarafından verilir).
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub default_download_dir: PathBuf,
    pub storage: StorageMode,
    pub listen_port: u16,
}

/// `/api/state` yanıtına eklenecek platforma özgü alanlar (ör. harici oynatıcılar).
pub type StateExtras = Box<dyn Fn() -> serde_json::Value + Send + Sync>;

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub download_dir: PathBuf,
    /// Meta veri gelince indirmeye başlamadan dosya seçimini kullanıcıya sor.
    #[serde(default)]
    pub ask_files: bool,
    /// Harici oynatıcıda (mpv) sesi çözmeden AV alıcısına gönder: TrueHD Atmos, DTS:X, DD+ Atmos.
    #[serde(default)]
    pub passthrough: bool,
    /// HyperDownload: ask for the files of every torrent that has more than one (torwatch asked only when it had two videos or more).
    #[serde(default)]
    pub ask_all_files: bool,
}

#[derive(Clone, Serialize)]
pub struct ChoiceFile {
    pub idx: usize,
    pub name: String,
    pub len: u64,
    pub kind: FileKind,
}

/// Kullanıcının seçmesini bekleyen dosya listesi (önerilen seçim işaretli gelir).
#[derive(Clone, Serialize)]
pub struct PendingChoice {
    pub files: Vec<ChoiceFile>,
    pub suggested: Vec<usize>,
}

pub enum PendingAttention { Failed, Choosing, Claimed }

/// Meta verisi henüz çözülmemiş (DHT/izleyici bekleyen) ekleme.
#[derive(Clone, Serialize)]
pub struct Pending {
    #[serde(skip)]
    retry: Option<AddSource>,
    pub key: u64,
    pub name: String,
    pub error: Option<String>,
    pub choice: Option<PendingChoice>,
    #[serde(skip)]
    options: AddOptions,
    #[serde(skip)]
    claim: Option<(String, Instant)>,
    #[serde(skip)]
    started: Instant,
    pub elapsed: u64,
}

#[derive(Clone, Default)]
pub struct AddOptions {
    pub dir: Option<PathBuf>,
    pub sort_by_kind: bool,
    pub use_suggested: bool,
    pub paused: bool,
    /// A preview always waits, even for one file. It is private until Download.
    pub preview: bool,
    pub ask: bool,
}

impl Pending {
    pub fn options(&self) -> &AddOptions { &self.options }

    pub fn claimed(&self) -> bool {
        self.claim.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(90))
    }
}

#[derive(Serialize)]
pub struct FileView {
    pub idx: usize,
    pub name: String,
    pub path: String,
    pub len: u64,
    pub progress: u64,
    pub included: bool,
    pub kind: FileKind,
    /// `0` = skipped/excluded, `1` = normal, `2` = high priority (download first).
    pub priority: u8,
}

#[derive(Serialize)]
pub struct TorrentView {
    pub id: usize,
    pub info_hash: String,
    pub name: String,
    pub state: &'static str,
    pub error: Option<String>,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub torrent_bytes: u64,
    pub finished: bool,
    pub added_at: Option<u64>,
    pub finished_at: Option<u64>,
    /// Bytes uploaded to peers since the torrent last started running.
    pub uploaded: u64,
    pub down: f64,
    pub up: f64,
    pub eta: Option<u64>,
    pub peers: u32,
    pub seen_peers: u32,
    pub file_count: usize,
    pub main_file: Option<usize>,
    pub output_folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FileView>>,
    /// Temizlenmiş film adı (bkz. `title::display_title`); ana dosya yoksa ham ad.
    pub display_title: String,
    pub year: Option<u16>,
    /// "UHD Remux", "1080p BluRay" gibi; bulunamazsa `None`.
    pub quality: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerView {
    pub address: String,
    pub client: Option<String>,
    pub transport: Option<String>,
    pub interested: bool,
    pub progress: Option<f64>,
    pub downloaded: u64,
    pub uploaded: u64,
}

pub struct Engine {
    pub session: Arc<Session>,
    settings: RwLock<Settings>,
    settings_path: PathBuf,
    /// `(kayıtlı, etkin)` indirme klasörü; kayıtlı klasör aynı kaldığı sürece `settings()` etkini gösterir.
    dir_override: Option<(PathBuf, PathBuf)>,
    /// Kayıtlı indirme klasörü açılamadığı için varsayılana düşüldüyse kullanıcıya iletisi.
    download_dir_fallback: Option<String>,
    data_dir: PathBuf,
    pending: Mutex<Vec<Pending>>,
    /// HyperDownload: which torrent an addition (by its pending key) became, so that a caller following the key finds the torrent.
    resolved: Mutex<HashMap<u64, usize>>,
    // Only the download manager owns a queue. Standalone sessions start as usual.
    admissions: OnceLock<Mutex<Vec<(u64, usize, bool)>>>,
    // The session does not record dates for restored torrents.
    times: Mutex<HashMap<usize, (u64, Option<u64>)>>,
    choosers: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Vec<usize>>>>,
    pending_seq: AtomicU64,
    focus_seq: AtomicU64,
    focus_id: Mutex<Option<usize>>,
    pub restart_needed: std::sync::atomic::AtomicBool,
    pub port: OnceLock<u16>,
    pub state_extras: OnceLock<StateExtras>,
    pub storage: StorageMode,
    /// Pencere kipindeki parça depoları (Disk kipinde boş kalır).
    pub window: Arc<crate::window_store::WindowRegistry>,
    pub ui: UiNotify,
    pub buffering: Arc<crate::buffer::Buffering>,
    media_cache: Mutex<HashMap<(String, usize), Arc<crate::demux::MediaInfo>>>,
    /// Ses izi başına Atmos sonuçları (kesin sonuçlar kalıcı), bkz. [`Engine::atmos`].
    atmos_cache: crate::atmos::AtmosCache,
    /// HLS dosya durumları ve segment önbelleği (`close`/`remove`'da silinir).
    pub hls: Arc<crate::hls::routes::HlsCore>,
    /// İzleme geçmişi (`<data_dir>/history.json`).
    pub history: crate::history::History,
    /// info hash -> eklenen kaynak (magnet URI / base64 .torrent); geçmiş girişi için.
    sources: Mutex<HashMap<String, String>>,
    /// Window kipinde bizim duraklattığımız ve pencere seçimi uygulanana dek tutulan torrent'ler.
    held: Mutex<HashSet<usize>>,
    /// Window kipinde oynatılamaz bulunan torrent'ler (id -> kullanıcıya gösterilecek ileti).
    window_errors: Mutex<HashMap<usize, String>>,
    /// Window kipinde parça dosyaları ilk doğrulama sonucuyla eşlenmiş torrent'ler.
    adopted: Mutex<HashSet<usize>>,
    /// `settle_window` çağrılarını sıraya koyar (eşzamanlı benimseme/başlatma olmasın).
    settle_locks: Mutex<HashMap<usize, Arc<tokio::sync::Mutex<()>>>>,
    /// Kullanıcının duraklattığı torrent'ler (info hash; `paused.json` ile kalıcı). Bizim iç
    /// `held` duraklatmamızdan ayrıdır: yeniden açılışta bunlar pencere uygulansa da duraklatılmış kalır.
    user_paused: Mutex<HashSet<String>>,
    /// `adopt_window`un ilk başarısız denemesi (zaman aşımı iletisi için).
    adopt_started: Mutex<HashMap<usize, std::time::Instant>>,
    /// Per-file download priority overrides (`info_hash -> file_idx -> 2` for High).
    file_priorities: Mutex<HashMap<String, HashMap<usize, u8>>>,
    /// Torrents downloading sequentially (`sequential.json`).
    sequential_torrents: Mutex<HashSet<String>>,
    /// Disk-missing errors for paused/stopped torrents.
    missing_errors: Mutex<HashMap<usize, String>>,
    /// Hash of the last applied piece mask per torrent id (avoids redundant `set_selected_pieces`).
    last_priority_hash: Mutex<HashMap<usize, u64>>,
    /// Cached sequential lookahead window per torrent id for hysteresis.
    last_sequential_window: Mutex<HashMap<usize, (usize, usize, usize)>>,
    /// Cumulative uploaded bytes persisted across pause/resume & restart (`uploaded.json`).
    uploaded_base: Mutex<HashMap<String, u64>>,
}

fn load_json_set(path: &Path) -> HashSet<String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn load_json_map(path: &Path) -> HashMap<String, String> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Pencere bakımının sonucu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maintained {
    /// Seçim pencereye daraltıldı (ya da oynatma yönetiyor).
    Applied,
    /// Henüz uygulanmadı (başka bir tick sürüyor); tekrar denenecek.
    Pending,
    /// Oynatılabilir video yok: hiçbir şey indirilmemeli.
    NoVideo,
}

/// Torrent'in ana video dosyası (önce indirilecekler arasından; `view` ile aynı kural).
fn main_video_file(h: &ManagedTorrent) -> Option<usize> {
    let meta = h.metadata.load_full()?;
    let only = h.only_files();
    let names: Vec<(usize, String, u64)> = meta
        .info
        .iter_file_details()
        .enumerate()
        .map(|(i, d)| {
            let p = d.filename.to_string();
            (i, p.rsplit(['/', '\\']).next().unwrap_or(&p).to_string(), d.len)
        })
        .collect();
    let pick = |only_included: bool| {
        media::main_video(
            names
                .iter()
                .filter(|f| !only_included || only.as_ref().is_none_or(|o| o.contains(&f.0)))
                .map(|f| (f.0, f.1.as_str(), f.2)),
        )
    };
    pick(true).or_else(|| pick(false))
}

fn load_settings(path: &Path, default_dir: &Path) -> Settings {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| Settings {
            download_dir: default_dir.to_path_buf(),
            ask_files: false,
            passthrough: false,
            ask_all_files: false,
        })
}

impl Engine {
    pub async fn start(cfg: EngineConfig, ui: UiNotify) -> anyhow::Result<Arc<Self>> {
        let data_dir = cfg.data_dir.as_path();
        let settings_path = data_dir.join("settings.json");
        let settings = load_settings(&settings_path, &cfg.default_download_dir);
        // Kayıtlı `download_dir` (settings.json) ASLA değiştirilmez/üzerine yazılmaz; oturum için ayrı
        // bir etkin klasör kullanılır. iOS'ta kapsayıcı UUID'si her kurulum/güncellemede değişir:
        // kayıtlı mutlak yol yabancı kapsayıcıyı gösterir (EPERM), bu yüzden Window kipinde hiç
        // güvenilmez. Diğer kiplerde kayıtlı klasör açılamazsa varsayılana düşülür (kalıcı değil).
        let persisted_dir = settings.download_dir.clone();
        let mut effective_dir =
            if cfg.storage == StorageMode::Window { cfg.default_download_dir.clone() } else { persisted_dir.clone() };
        let mut download_dir_fallback = None;
        if let Err(e) = std::fs::create_dir_all(&effective_dir) {
            tracing::warn!("indirme klasörü oluşturulamadı ({effective_dir:?}): {e}; varsayılana dönülüyor");
            download_dir_fallback = Some(format!(
                "İndirme klasörü kullanılamıyor ({}); geçici olarak varsayılan klasör kullanılıyor",
                effective_dir.display()
            ));
            effective_dir = cfg.default_download_dir.clone();
            std::fs::create_dir_all(&effective_dir)
                .with_context(|| format!("klasör oluşturulamadı: {effective_dir:?}"))?;
        }
        let dir_override = (effective_dir != persisted_dir).then(|| (persisted_dir, effective_dir.clone()));

        let window = Arc::new(crate::window_store::WindowRegistry::new(data_dir.join("window")));
        let window_mode = cfg.storage == StorageMode::Window;
        // Window kipinde de torrent'ler ve pencere parçaları yeniden açılışta korunur (Task 14b);
        // yalnızca oturumda karşılığı olmayan dizinler aşağıda (oturum kurulunca) temizlenir.
        if window_mode {
            let root = data_dir.join("window");
            std::fs::create_dir_all(&root)
                .with_context(|| format!("pencere klasörü oluşturulamadı: {root:?}"))?;
        }
        let make_opts = |port: u16| SessionOptions {
            // Pencere kipinde fastresume KAPALI: pencere silmeleri have-bitfield'ını bayatlatır; geri
            // yüklenen torrent ilk doğrulamadan (parça dosyalarını hash'leyerek) geçer.
            fastresume: !window_mode,
            persistence: Some(SessionPersistenceConfig::Json { folder: Some(data_dir.join("session")) }),
            // Geri yüklenenler duraklatılmış başlar; pencere uygulanınca bakım döngüsü başlatır.
            restore_paused: window_mode,
            default_storage_factory: window_mode
                .then(|| WindowStorageFactory::new(window.clone()).boxed()),
            listen: Some(ListenerOptions {
                mode: ListenerMode::TcpAndUtp,
                listen_addr: SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
                enable_upnp_port_forwarding: true,
                ..Default::default()
            }),
            client_name_and_version: Some(format!("torwatch {}", env!("CARGO_PKG_VERSION"))),
            // the DHT's state in this engine's own data folder: the library's default is one file for every program on the PC, and a
            // second engine (a portable copy beside the installed one, a test while it runs) failed to start on it
            dht: Some(librqbit::DhtSessionConfig {
                persistence: Some(librqbit::dht::DhtPersistenceConfig { config_filename: Some(data_dir.join("dht.json")), ..Default::default() }),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Sabit port gelen bağlantılar (ve UPnP) için daha iyi; doluysa rastgele port.
        let session = match Session::new_with_opts(effective_dir.clone(), make_opts(cfg.listen_port)).await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("{} portu açılamadı ({e:#}), rastgele port deneniyor", cfg.listen_port);
                Session::new_with_opts(effective_dir.clone(), make_opts(0)).await?
            }
        };

        // Geri yüklenen torrent'ler: pencere seçimi uygulanana dek tutulur (`add_managed` kuralı) ve
        // oturumda karşılığı olmayan pencere dizinleri silinir.
        let mut restored = HashSet::new();
        if window_mode {
            let found: Vec<(usize, String)> =
                session.with_torrents(|it| it.map(|(id, h)| (id, h.info_hash().as_string())).collect());
            let hashes: HashSet<String> = found.iter().map(|(_, h)| h.clone()).collect();
            restored.extend(found.iter().map(|(id, _)| *id));
            let n = window.remove_orphans(&hashes);
            if n > 0 {
                tracing::info!("{n} yetim pencere girdisi silindi");
            }
        }

        let buffering = Arc::new(crate::buffer::Buffering::new(window_mode.then(|| window.clone())));
        let engine = Arc::new(Self {
            session,
            settings: RwLock::new(settings),
            dir_override,
            download_dir_fallback,
            data_dir: data_dir.to_path_buf(),
            settings_path,
            pending: Mutex::new(Vec::new()),
            resolved: Mutex::new(HashMap::new()),
            admissions: OnceLock::new(),
            times: Mutex::new(HashMap::new()),
            choosers: Mutex::new(HashMap::new()),
            pending_seq: AtomicU64::new(1),
            focus_seq: AtomicU64::new(0),
            focus_id: Mutex::new(None),
            restart_needed: Default::default(),
            port: OnceLock::new(),
            state_extras: OnceLock::new(),
            storage: cfg.storage,
            window,
            ui,
            buffering,
            media_cache: Default::default(),
            atmos_cache: Default::default(),
            hls: Default::default(),
            history: crate::history::History::load(data_dir),
            sources: Mutex::new(load_json_map(&data_dir.join("sources.json"))),
            user_paused: Mutex::new(load_json_set(&data_dir.join("paused.json"))),
            adopt_started: Default::default(),
            held: Mutex::new(restored),
            window_errors: Default::default(),
            adopted: Default::default(),
            settle_locks: Default::default(),
            file_priorities: Mutex::new(
                std::fs::read(data_dir.join("priorities.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default(),
            ),
            sequential_torrents: Mutex::new(load_json_set(&data_dir.join("sequential.json"))),
            missing_errors: Default::default(),
            last_priority_hash: Default::default(),
            last_sequential_window: Default::default(),
            uploaded_base: Mutex::new(
                std::fs::read(data_dir.join("uploaded.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default(),
            ),
        });
        if window_mode {
            engine.spawn_window_maintainer();
        }
        {
            let weak = Arc::downgrade(&engine);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let Some(p_eng) = weak.upgrade() else { break };
                    let ids: Vec<usize> = {
                        let map = p_eng.file_priorities.lock().unwrap_or_else(|e| e.into_inner());
                        let seq = p_eng.sequential_torrents.lock().unwrap_or_else(|e| e.into_inner());
                        if map.is_empty() && seq.is_empty() {
                            Vec::new()
                        } else {
                            p_eng.session.with_torrents(|it| {
                                it.filter_map(|(id, h)| {
                                    let ih = h.shared().info_hash.as_string();
                                    let st = h.stats();
                                    let has_high = map.get(&ih).is_some_and(|m| m.values().any(|&v| v == 2));
                                    let is_seq = seq.contains(&ih);
                                    ((has_high || is_seq)
                                        && !is_all_included_finished(h, &st)
                                        && !matches!(st.state, TorrentStatsState::Paused))
                                    .then_some(id)
                                })
                                .collect()
                            })
                        }
                    };
                    for id in ids {
                        let _ = p_eng.apply_priorities(id).await;
                    }
                }
            });
        }
        Ok(engine)
    }

    /// Oturumu durdurur (torrent'ler duraklatılır, ağ görevleri biter). Veriler ve oturum kaydı
    /// yerinde kalır; aynı `data_dir` ile yeniden başlatınca torrent'ler geri gelir.
    pub async fn shutdown(&self) {
        let live_snapshots: Vec<(String, u64)> = self.session.with_torrents(|it| {
            it.map(|(_, h)| (h.shared().info_hash.as_string(), h.stats().uploaded_bytes)).collect()
        });
        let mut changed = false;
        {
            let mut base = self.uploaded_base.lock().unwrap_or_else(|e| e.into_inner());
            for (hash, cur) in live_snapshots {
                if cur > 0 {
                    let entry = base.entry(hash).or_insert(0);
                    *entry = entry.saturating_add(cur);
                    changed = true;
                }
            }
        }
        if changed {
            let path = self.data_dir.join("uploaded.json");
            let bytes = {
                let map = self.uploaded_base.lock().unwrap_or_else(|e| e.into_inner());
                serde_json::to_vec_pretty(&*map).ok()
            };
            if let Some(b) = bytes {
                let _ = tokio::task::spawn_blocking(move || crate::history::write_atomic_sync(&path, &b, "uploaded.json")).await;
            }
        }
        self.session.stop().await;
    }

    fn save_uploaded(&self) {
        let path = self.data_dir.join("uploaded.json");
        let bytes = {
            let map = self.uploaded_base.lock().unwrap_or_else(|e| e.into_inner());
            serde_json::to_vec_pretty(&*map).ok()
        };
        if let Some(b) = bytes {
            crate::history::write_atomic_bg(path, b, "uploaded.json");
        }
    }

    fn forget_uploaded(&self, hash: &str) {
        if self.uploaded_base.lock().unwrap_or_else(|e| e.into_inner()).remove(hash).is_some() {
            self.save_uploaded();
        }
    }

    fn total_uploaded(&self, info_hash: &str, live_uploaded: u64) -> u64 {
        self.uploaded_base
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(info_hash)
            .copied()
            .unwrap_or(0)
            .saturating_add(live_uploaded)
    }

    pub fn total_uploaded_for(&self, info_hash: &str) -> u64 {
        let live = self.session.with_torrents(|it| {
            for (_, h) in it {
                if h.shared().info_hash.as_string() == info_hash {
                    return h.stats().uploaded_bytes;
                }
            }
            0
        });
        self.total_uploaded(info_hash, live)
    }

    pub fn settings(&self) -> Settings {
        let mut s = self.settings.read().unwrap().clone();
        if let Some((persisted, effective)) = &self.dir_override {
            if s.download_dir == *persisted {
                s.download_dir = effective.clone();
            }
        }
        s
    }

    /// Kayıtlı indirme klasörü kullanılamadığında geçici olarak varsayılana düşüldüyse iletisi.
    pub fn download_dir_fallback(&self) -> Option<&str> {
        self.download_dir_fallback.as_deref()
    }

    pub fn set_download_dir(&self, dir: PathBuf) -> anyhow::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut s = self.settings.write().unwrap();
        if s.download_dir != dir {
            s.download_dir = dir;
            self.restart_needed.store(true, Ordering::Relaxed);
        }
        crate::history::write_atomic(&self.settings_path, &serde_json::to_vec_pretty(&*s)?)?;
        Ok(())
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port.get().copied().unwrap_or(0))
    }

    pub fn stream_url(&self, id: usize, file: usize) -> String {
        format!("{}/api/torrents/{id}/stream/{file}", self.base_url())
    }

    /// Arayüze "bu torrent'i aç" sinyali (yeni eklenen veya dışarıdan gelen).
    fn focus(&self, id: usize) {
        *self.focus_id.lock().unwrap() = Some(id);
        self.focus_seq.fetch_add(1, Ordering::Relaxed);
        (self.ui)(UiEvent::Focus);
    }

    pub fn focus_state(&self) -> (u64, Option<usize>) {
        (
            self.focus_seq.load(Ordering::Relaxed),
            *self.focus_id.lock().unwrap(),
        )
    }

    pub fn pending(&self) -> Vec<Pending> {
        let mut list = self.pending.lock().unwrap();
        // Hatalı eklemeler bir süre görünür kalır, sonra kendiliğinden düşer.
        list.retain(|p| p.error.is_none() || p.started.elapsed() < Duration::from_secs(30));
        list.iter()
            .filter(|p| !p.options.preview)
            .cloned()
            .map(|mut p| {
                p.elapsed = p.started.elapsed().as_secs();
                p
            })
            .collect()
    }

    pub fn preview(&self, key: u64) -> Option<Pending> {
        let mut list = self.pending.lock().unwrap();
        let p = list.iter_mut().find(|p| p.key == key && p.options.preview)?;
        p.started = Instant::now();
        Some(p.clone())
    }

    pub fn discard_preview(&self, key: u64) {
        let mut list = self.pending.lock().unwrap();
        if let Some(i) = list.iter().position(|p| p.key == key && p.options.preview) {
            list.remove(i);
            self.choosers.lock().unwrap().remove(&key);
        }
    }

    pub fn claim_choice(&self, key: u64, owner: &str, release: bool) -> bool {
        let mut list = self.pending.lock().unwrap();
        let Some(p) = list.iter_mut().find(|p| p.key == key && !p.options.preview && p.choice.is_some()) else { return false };
        if p.claimed() && (owner.is_empty() || p.claim.as_ref().is_some_and(|(id, _)| id != owner)) {
            return false;
        }
        p.claim = (!release).then(|| (owner.to_owned(), Instant::now()));
        true
    }

    pub fn dismiss_pending(&self, key: u64) {
        self.pending.lock().unwrap().retain(|p| p.key != key);
        // Bekleyen seçim varsa kanal kapanır, ekleme "iptal" ile biter.
        self.choosers.lock().unwrap().remove(&key);
    }

    pub fn set_ask_files(&self, on: bool) -> anyhow::Result<()> {
        self.update_settings(|s| s.ask_files = on)
    }

    // The standalone manager owns these preferences in options.json.
    pub fn apply_preferences(&self, ask: bool, passthrough: bool) {
        let mut settings = self.settings.write().unwrap();
        settings.ask_files = ask;
        settings.ask_all_files = true;
        settings.passthrough = passthrough;
    }

    /// HyperDownload: ask for the files of every torrent with more than one.
    pub fn set_ask_all_files(&self, on: bool) -> anyhow::Result<()> {
        self.update_settings(|s| s.ask_all_files = on)
    }

    /// The torrent the addition with this pending key became, once it has.
    pub fn resolved(&self, key: u64) -> Option<usize> {
        self.resolved.lock().unwrap().get(&key).copied()
    }

    pub fn enable_queue(&self) {
        self.admissions.get_or_init(Default::default);
    }

    /// Newly managed torrents only. A duplicate link must not resume a paused download.
    pub fn take_additions(&self) -> Vec<(u64, usize, bool)> {
        self.admissions.get().map(|list| std::mem::take(&mut *list.lock().unwrap())).unwrap_or_default()
    }

    // Queue maintenance does not need a copy of every file in every open chooser.
    pub fn pending_keys(&self) -> HashSet<u64> {
        // A failed addition keeps its queue options until dismissed or expired.
        self.pending.lock().unwrap().iter().map(|p| p.key).collect()
    }

    // A background observer should not copy every filename in an open chooser on each tick.
    pub fn pending_attention(&self) -> Vec<(u64, PendingAttention)> {
        self.pending.lock().unwrap().iter().filter(|p| !p.options.preview).filter_map(|p| {
            let state = if p.error.is_some() { PendingAttention::Failed }
                else if p.choice.is_none() { return None; }
                else if p.claimed() || p.started.elapsed() < Duration::from_secs(2) { PendingAttention::Claimed }
                else { PendingAttention::Choosing };
            Some((p.key, state))
        }).collect()
    }

    pub fn set_passthrough(&self, on: bool) -> anyhow::Result<()> {
        self.update_settings(|s| s.passthrough = on)
    }

    fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> anyhow::Result<()> {
        let mut s = self.settings.write().unwrap();
        f(&mut s);
        crate::history::write_atomic(&self.settings_path, &serde_json::to_vec_pretty(&*s)?)?;
        Ok(())
    }

    /// Like [`Engine::accept`], optionally overriding the output directory for a non-preview pending torrent before sending files.
    pub fn choose_in(&self, key: u64, files: Vec<usize>, output_dir: Option<PathBuf>) -> anyhow::Result<()> {
        if let Some(dir) = output_dir.filter(|p| !p.as_os_str().is_empty()) {
            let mut list = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = list.iter_mut().find(|p| p.key == key) {
                p.options.dir = Some(dir);
            }
        }
        self.accept(key, Some(files), None, "")
    }

    /// Seçim penceresinden gelen dosyalar; beklemedeki eklemeyi sürdürür.
    pub fn choose(&self, key: u64, files: Vec<usize>) -> anyhow::Result<()> {
        self.accept(key, Some(files), None, "")
    }

    pub fn accept(&self, key: u64, files: Option<Vec<usize>>, options: Option<AddOptions>, owner: &str) -> anyhow::Result<()> {
        let mut list = self.pending.lock().unwrap();
        let p = list.iter_mut().find(|p| p.key == key).context("The addition has expired.")?;
        anyhow::ensure!(p.options.preview == options.is_some(), "This addition is no longer available.");
        anyhow::ensure!(p.error.is_none(), "Could not read the torrent.");
        anyhow::ensure!(!p.claimed() || p.claim.as_ref().is_some_and(|(id, _)| id == owner), "Files are being chosen elsewhere.");
        // Download may beat the sheet's next metadata poll by a few milliseconds.
        let files = files.or_else(|| {
            if options.as_ref()?.use_suggested { Some(p.choice.as_ref()?.suggested.clone()) } else { None }
        });
        if let Some(mut files) = files {
            let n = p.choice.as_ref().context("No file list is waiting.")?.files.len();
            files.sort_unstable();
            files.dedup();
            anyhow::ensure!(!files.is_empty() && files.iter().all(|i| *i < n), "Choose at least one valid file.");
            let tx = self.choosers.lock().unwrap().remove(&key).context("The file list has closed.")?;
            tx.send(files).map_err(|_| anyhow::anyhow!("The addition was cancelled."))?;
            p.choice = None;
        }
        if let Some(options) = options {
            p.options = options;
        }
        Ok(())
    }

    async fn ask_choice(&self, key: u64, files: &[(String, u64)], suggested: Option<Vec<usize>>) -> anyhow::Result<Vec<usize>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let choice = PendingChoice {
            files: files
                .iter()
                .enumerate()
                .map(|(idx, (path, len))| ChoiceFile {
                    idx,
                    name: path.clone(),
                    len: *len,
                    kind: media::kind_of(path),
                })
                .collect(),
            suggested: suggested.unwrap_or_else(|| (0..files.len()).collect()),
        };
        let visible = {
            let mut list = self.pending.lock().unwrap();
            let p = list.iter_mut().find(|p| p.key == key).context("Addition cancelled.")?;
            if p.options.use_suggested { return Ok(choice.suggested); }
            self.choosers.lock().unwrap().insert(key, tx);
            p.choice = Some(choice);
            !p.options.preview
        };
        if visible { (self.ui)(UiEvent::Focus); }
        rx.await.map_err(|_| anyhow::anyhow!("İptal edildi"))
    }

    /// Ekleme arka planda sürer: magnet'te meta veri birkaç saniye ile dakikalar arası sürebilir.
    pub fn add(self: &Arc<Self>, source: AddSource) -> u64 {
        self.add_with(source, AddOptions::default())
    }

    pub fn add_with(self: &Arc<Self>, source: AddSource, options: AddOptions) -> u64 {
        let key = self.pending_seq.fetch_add(1, Ordering::Relaxed);
        let preview = options.preview;
        self.pending.lock().unwrap().push(Pending {
            retry: None,
            key,
            options,
            claim: None,
            name: source.display_name(),
            error: None,
            choice: None,
            started: Instant::now(),
            elapsed: 0,
        });
        self.spawn_add(key, source, preview);
        key
    }

    fn spawn_add(self: &Arc<Self>, key: u64, source: AddSource, preview: bool) {
        let this = self.clone();
        tokio::spawn(async move {
            let res = tokio::select! {
                result = this.add_inner(key, source.clone()) => result,
                _ = this.wait_for_discard(key), if preview => return,
            };
            let mut list = this.pending.lock().unwrap();
            match res {
                Ok(id) => {
                    this.resolved.lock().unwrap().insert(key, id);
                    this.record_source(id, &source);
                    list.retain(|p| p.key != key);
                    drop(list);
                    this.focus(id);
                }
                Err(e) => {
                    tracing::warn!("torrent eklenemedi: {e:#}");
                    if let Some(p) = list.iter_mut().find(|p| p.key == key) {
                        p.error = Some(friendly_error(&e));
                        if !p.options.preview { p.retry = Some(source); }
                        p.started = Instant::now();
                    }
                }
            }
        });
    }

    // Reuse the key so clients following the magnet and its queue and seed limits stay together.
    pub fn retry_pending(self: &Arc<Self>, key: u64) -> anyhow::Result<()> {
        let mut list = self.pending.lock().unwrap();
        let p = list.iter_mut().find(|p| p.key == key).context("This addition has expired.")?;
        let source = p.retry.take().context("This addition cannot be retried.")?;
        p.started = Instant::now();
        p.error = None;
        p.claim = None;
        drop(list);
        self.spawn_add(key, source, false);
        Ok(())
    }

    // A closed window must not leave a metadata lookup or a choice channel alive.
    async fn wait_for_discard(&self, key: u64) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut list = self.pending.lock().unwrap();
            let Some(i) = list.iter().position(|p| p.key == key) else { return };
            if list[i].options.preview && list[i].started.elapsed() > Duration::from_secs(300) {
                list.remove(i);
                self.choosers.lock().unwrap().remove(&key);
                return;
            }
        }
    }

    async fn add_inner(&self, key: u64, source: AddSource) -> anyhow::Result<usize> {
        let listing = self
            .session
            .add_torrent(
                source.to_add(),
                Some(AddTorrentOptions {
                    list_only: true,
                    ..Default::default()
                }),
            )
            .await?;
        let ListOnlyResponse {
            info,
            seen_peers,
            torrent_bytes,
            output_folder,
            ..
        } = match listing {
            AddTorrentResponse::ListOnly(r) => r,
            AddTorrentResponse::AlreadyManaged(id, _) | AddTorrentResponse::Added(id, _) => {
                return Ok(id);
            }
        };

        let files: Vec<(String, u64)> = info
            .iter_file_details()
            .map(|d| (d.filename.to_string(), d.len))
            .collect();
        let suggested = media::pick_files(&files);
        // Yalnızca ≥2 aday video varsa sor; tek video + altyazı/nfo için öneri doğrudan uygulanır.
        let s = self.settings();
        let options = || self.pending.lock().unwrap().iter().find(|p| p.key == key)
            .map(|p| p.options.clone()).context("Addition cancelled.");
        let initial = options()?;
        let only_files = if initial.preview || initial.ask || (!initial.use_suggested && s.ask_files && files.len() > 1 && (s.ask_all_files || media::needs_choice(&files))) {
            let chosen = self.ask_choice(key, &files, suggested).await?;
            (chosen.len() < files.len()).then_some(chosen)
        } else {
            suggested
        };

        let opts = options()?;
        // Preserve the torrent's own subfolder when changing the destination drive.
        let folder = opts.dir.map(|mut root| {
            if opts.sort_by_kind {
                let main = match &only_files {
                    Some(ids) => ids.iter().filter_map(|&i| files.get(i)).max_by_key(|f| f.1),
                    None => files.iter().max_by_key(|f| f.1),
                };
                if let Some((path, _)) = main && let Some(kind) = crate::folders::by_kind(path) {
                    root.push(kind);
                }
            }
            root.join(output_folder.strip_prefix(&s.download_dir).unwrap_or(Path::new("")))
        });
        self.add_to(torrent_bytes, only_files, seen_peers, folder, opts.paused, Some(key)).await
    }

    /// Meta verisi hazır torrent'i oturuma ekler. Window kipinde duraklatılmış eklenir, pencere
    /// bakımı (yalnızca meta + devam konumu çevresi) kurulur ve sonra başlatılır; böylece film
    /// oynatılmadan da bütün dosya indirilmez.
    pub async fn add_managed(
        &self,
        torrent_bytes: Bytes,
        only_files: Option<Vec<usize>>,
        initial_peers: Vec<SocketAddr>,
    ) -> anyhow::Result<usize> {
        self.add_to(torrent_bytes, only_files, initial_peers, None, false, None).await
    }

    async fn add_to(&self, torrent_bytes: Bytes, only_files: Option<Vec<usize>>, initial_peers: Vec<SocketAddr>,
        folder: Option<PathBuf>, paused: bool, key: Option<u64>) -> anyhow::Result<usize> {
        let window = self.storage == StorageMode::Window;
        let admission = key.zip(self.admissions.get());
        let res = self
            .session
            .add_torrent(
                AddTorrent::from_bytes(torrent_bytes),
                Some(AddTorrentOptions {
                    only_files,
                    overwrite: true,
                    initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
                    output_folder: folder.map(|p| p.to_string_lossy().into_owned()),
                    paused: window || paused || admission.is_some(),
                    ..Default::default()
                }),
            )
            .await?;
        match res {
            AddTorrentResponse::Added(id, h) => {
                self.times.lock().unwrap().insert(id, (crate::history::now_unix(), None));
                if paused { self.set_user_paused(&h.info_hash().as_string(), true); }
                if let Some((key, list)) = admission {
                    list.lock().unwrap().push((key, id, paused));
                }
                if window {
                    // Pencere seçimi uygulanana dek duraklatılmış kalır (tam seçimle ASLA başlamaz);
                    // uygulanamazsa bakım döngüsü yeniden dener ve başarınca başlatır.
                    self.held.lock().unwrap().insert(id);
                    let ready = tokio::time::timeout(Duration::from_secs(30), h.wait_until_initialized()).await;
                    if matches!(ready, Ok(Ok(()))) {
                        self.settle_window(id).await;
                    } else {
                        tracing::warn!("torrent başlatılamadı; duraklatılmış tutuluyor, bakım yeniden deneyecek");
                    }
                }
                Ok(id)
            }
            AddTorrentResponse::AlreadyManaged(id, _) => Ok(id),
            AddTorrentResponse::ListOnly(_) => anyhow::bail!("beklenmeyen yanıt"),
        }
    }

    /// Pencere seçimi uygulanmadığı için bizim duraklattığımız torrent mi? Böyle bir torrent
    /// kullanıcı tarafından başlatılamaz (tam seçimle indirmeye düşerdi).
    pub fn window_blocked(&self, id: usize) -> Option<String> {
        if let Some(m) = self.window_errors.lock().unwrap().get(&id) {
            return Some(m.clone());
        }
        self.held.lock().unwrap().contains(&id).then(|| "Torrent hazırlanıyor, biraz bekle".to_string())
    }

    /// Window kipinde hafif pencere bakımı: ana video için seçimi meta + devam konumu çevresine
    /// daraltır (bkz. [`crate::buffer::Buffering::maintain`]). Disk kipinde no-op.
    pub async fn maintain_window(&self, id: usize) -> anyhow::Result<Maintained> {
        if self.storage != StorageMode::Window {
            return Ok(Maintained::Applied);
        }
        let h = self.handle(id)?;
        anyhow::ensure!(h.metadata.load_full().is_some(), "meta veri yok");
        let Some(file) = self.window_video_file(&h) else { return Ok(Maintained::NoVideo) };
        let (secs, dur) = self
            .history
            .get(&h.info_hash().as_string())
            .filter(|e| e.file == file)
            .map(|e| (e.position_secs, e.duration_secs))
            .unwrap_or((0.0, None));
        Ok(if self.buffering.maintain(h, id, file, secs, dur).await? { Maintained::Applied } else { Maintained::Pending })
    }

    /// Pencerelenecek video: geçmişteki dosya geçerli bir videoysa o (en son oynatılan), değilse ana video.
    fn window_video_file(&self, h: &ManagedTorrent) -> Option<usize> {
        let meta = h.metadata.load_full()?;
        let hist = self.history.get(&h.info_hash().as_string()).map(|e| e.file);
        if let Some(f) = hist {
            let valid = meta.file_infos.get(f).is_some_and(|fi| !fi.attrs.padding)
                && meta
                    .info
                    .iter_file_details()
                    .nth(f)
                    .is_some_and(|d| media::kind_of(&d.filename.to_string()) == media::FileKind::Video);
            if valid {
                return Some(f);
            }
        }
        main_video_file(h)
    }

    /// Bakımı dener ve sonucu işler: uygulandıysa tutulan torrent başlatılır; oynatılabilir video
    /// yoksa torrent duraklatılır (hiçbir şey indirilmez) ve kullanıcıya bir ileti gösterilir;
    /// aksi halde duraklatılmış kalır, döngü yeniden dener. Tam seçimle indirmeye ASLA düşmez.
    async fn settle_window(&self, id: usize) {
        // Torrent başına kilit: bir torrent'in uzun bakımı diğerlerini bekletmez.
        let lock = self.settle_locks.lock().unwrap().entry(id).or_default().clone();
        let _serial = lock.lock().await;
        if !self.adopt_window(id) {
            return; // ilk doğrulama sürüyor; hiçbir şey başlatılmaz
        }
        match self.maintain_window(id).await {
            Ok(Maintained::Applied) => {
                self.window_errors.lock().unwrap().remove(&id);
                if self.held.lock().unwrap().remove(&id) {
                    if let Ok(h) = self.handle(id) {
                        // Kullanıcının duraklattığı torrent pencere/benimseme sonrası da duraklatılmış kalır.
                        let user_paused = self.user_paused.lock().unwrap().contains(&h.info_hash().as_string());
                        if !user_paused {
                            if let Err(e) = self.session.unpause(&h).await {
                                tracing::warn!("torrent başlatılamadı: {e:#}");
                            }
                        }
                    }
                }
            }
            Ok(Maintained::NoVideo) => {
                // Yalnızca bizim tuttuğumuz (add_managed ile eklenen, duraklatılmış) torrent'ler: seçim
                // hiç uygulanmaz, torrent duraklatılmış kalır ve kullanıcıya ileti gösterilir. (Oturuma
                // doğrudan eklenenlere dokunulmaz; üretimde tüm eklemeler add_managed'dan geçer.)
                if self.held.lock().unwrap().contains(&id) {
                    self.window_errors
                        .lock()
                        .unwrap()
                        .insert(id, "Bu torrentte oynatılabilir video yok".into());
                }
            }
            Ok(Maintained::Pending) => {}
            Err(e) => tracing::debug!("pencere bakımı: {e:#}"),
        }
    }

    /// Yeniden açılışta: ilk doğrulama bitince (torrent duraklatılmış durumda) hash'i tutan
    /// parça dosyalarını `WindowStore`un `complete` (tahliye edilebilir) kümesine alır, geri
    /// kalanını siler. `false`: doğrulama henüz bitmedi. Oturumda canlı eklenmiş (indirme süren)
    /// torrent'lerde yapılacak bir şey yoktur (`on_piece_completed` zaten işler).
    fn adopt_window(&self, id: usize) -> bool {
        if self.adopted.lock().unwrap().contains(&id) {
            return true;
        }
        let Ok(h) = self.handle(id) else { return false };
        match h.stats().state {
            TorrentStatsState::Paused => {
                let hash = h.info_hash().as_string();
                let Some(store) = self.window.store(&hash) else { return true };
                let Ok((bf, n)) = librqbit::api::Api::new(self.session.clone(), None)
                    .api_dump_haves(librqbit::api::TorrentIdOrHash::Id(id))
                else {
                    self.adopt_failed(id, "parça bilgisi okunamadı");
                    return false;
                };
                let have: Vec<bool> = (0..n as usize).map(|i| bf.get(i).map(|b| *b).unwrap_or(false)).collect();
                let (kept, removed) = store.adopt_verified(&have);
                tracing::info!(%hash, kept, removed, "pencere parçaları doğrulandı");
            }
            TorrentStatsState::Live => {}
            TorrentStatsState::Error => {
                self.adopt_failed(id, "torrent hata durumunda");
                return false;
            }
            _ => return false,
        }
        self.adopted.lock().unwrap().insert(id);
        self.adopt_started.lock().unwrap().remove(&id);
        true
    }

    /// Benimseme ~30 sn boyunca ilerleyemezse log + kullanıcıya Türkçe ileti (bir kez).
    fn adopt_failed(&self, id: usize, why: &str) {
        let since = *self.adopt_started.lock().unwrap().entry(id).or_insert_with(std::time::Instant::now);
        if since.elapsed() >= Duration::from_secs(30) {
            let mut errs = self.window_errors.lock().unwrap();
            if !errs.contains_key(&id) {
                tracing::warn!(id, "pencere doğrulaması tamamlanamadı: {why}");
                errs.insert(id, "Torrent doğrulanamadı; kaldırıp yeniden ekle".into());
            }
        }
    }

    /// Window kipinde oturumdaki her torrent için bakımı sürdürür (eklenme yolundan bağımsız;
    /// ör. oturumda başka yoldan eklenenler).
    fn spawn_window_maintainer(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(e) = weak.upgrade() else { break };
                let ids: Vec<usize> = e.session.with_torrents(|it| it.map(|(id, _)| id).collect());
                for id in ids {
                    e.settle_window(id).await;
                }
            }
        });
    }

    pub fn file_priority(&self, info_hash: &str, idx: usize, included: bool) -> u8 {
        if !included {
            return 0;
        }
        self.file_priorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(info_hash)
            .and_then(|m| m.get(&idx).copied())
            .filter(|&p| p == 2)
            .unwrap_or(1)
    }

    fn save_priorities(&self) {
        let path = self.data_dir.join("priorities.json");
        let bytes = {
            let map = self.file_priorities.lock().unwrap_or_else(|e| e.into_inner());
            serde_json::to_vec_pretty(&*map).ok()
        };
        if let Some(b) = bytes {
            crate::history::write_atomic_bg(path, b, "priorities.json");
        }
    }

    pub fn is_sequential(&self, info_hash: &str) -> bool {
        self.sequential_torrents.lock().unwrap_or_else(|e| e.into_inner()).contains(info_hash)
    }

    fn save_sequential(&self) {
        let path = self.data_dir.join("sequential.json");
        let list: Vec<String> = self
            .sequential_torrents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        if let Ok(b) = serde_json::to_vec(&list) {
            crate::history::write_atomic_bg(path, b, "sequential.json");
        }
    }

    pub async fn set_sequential(&self, id: usize, on: bool) -> anyhow::Result<()> {
        let handle = self.handle(id)?;
        let info_hash = handle.shared().info_hash.as_string();
        let changed = {
            let mut set = self.sequential_torrents.lock().unwrap_or_else(|e| e.into_inner());
            if on { set.insert(info_hash) } else { set.remove(&info_hash) }
        };
        if changed {
            self.save_sequential();
        }
        self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.apply_priorities(id).await
    }

    pub async fn apply_priorities(&self, id: usize) -> anyhow::Result<()> {
        let handle = self.handle(id)?;
        let Some(meta) = handle.metadata.load_full() else {
            return Ok(());
        };
        let total_pieces = meta.info.lengths().total_pieces() as usize;
        let piece_len = meta.info.lengths().default_piece_length() as u64;
        if total_pieces == 0 || piece_len == 0 {
            return Ok(());
        }
        let info_hash = handle.shared().info_hash.as_string();
        let only = handle.only_files();
        let stats = handle.stats();
        let prios = self
            .file_priorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&info_hash)
            .cloned()
            .unwrap_or_default();

        let mut high_unfinished = Vec::new();
        let mut all_included = Vec::new();
        for (idx, fi) in meta.file_infos.iter().enumerate() {
            let inc = only.as_ref().is_none_or(|o| o.contains(&idx));
            if !inc {
                continue;
            }
            all_included.push((fi.offset_in_torrent, fi.len));
            let done = stats.file_progress.get(idx).copied().unwrap_or(0);
            if prios.get(&idx).copied() == Some(2) && done < fi.len {
                high_unfinished.push((fi.offset_in_torrent, fi.len));
            }
        }
        let target = if high_unfinished.is_empty() { &all_included } else { &high_unfinished };
        let selected = if self.is_sequential(&info_hash) {
            let have: Vec<bool> = match librqbit::api::Api::new(self.session.clone(), None)
                .api_dump_haves(librqbit::api::TorrentIdOrHash::Id(id))
            {
                Ok((bf, n)) => (0..total_pieces).map(|i| i < n as usize && bf.get(i).is_some_and(|v| *v)).collect(),
                Err(_) => vec![false; total_pieces],
            };
            let prev_win = self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied();
            if let Some((f_start, w_end, w_len)) = prev_win
                && !should_slide_sequential_window(f_start, w_end, w_len, &have)
            {
                return Ok(());
            }
            let (mask, next_win) = compute_sequential_mask_with_window(total_pieces, piece_len, target, &have);
            if let Some(nw) = next_win {
                self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).insert(id, nw);
            } else {
                self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            }
            mask
        } else {
            let mut sel = vec![false; total_pieces];
            for &(offset, len) in target {
                if len == 0 {
                    continue;
                }
                let first = (offset / piece_len) as usize;
                let last = ((offset + len).div_ceil(piece_len).max(first as u64 + 1) as usize).min(total_pieces);
                for slot in sel.iter_mut().take(last).skip(first.min(total_pieces)) {
                    *slot = true;
                }
            }
            sel
        };
        if !selected.iter().any(|&s| s) {
            return Ok(());
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        selected.hash(&mut hasher);
        let mask_hash = hasher.finish();
        if self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied() == Some(mask_hash) {
            return Ok(());
        }
        if handle.set_selected_pieces(&selected).is_ok() {
            self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).insert(id, mask_hash);
        }
        Ok(())
    }

    pub async fn set_file_priority(&self, id: usize, file_idx: usize, priority: u8) -> anyhow::Result<()> {
        self.set_file_priorities(id, &[(file_idx, priority)]).await
    }

    pub async fn set_file_priorities(&self, id: usize, updates: &[(usize, u8)]) -> anyhow::Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let handle = self.handle(id)?;
        handle.wait_until_initialized().await?;
        let Some(meta) = handle.metadata.load_full() else {
            anyhow::bail!("metadata is not ready yet");
        };
        let file_count = meta.file_infos.len();
        for &(file_idx, priority) in updates {
            anyhow::ensure!(file_idx < file_count, "file index out of range");
            anyhow::ensure!(priority <= 2, "priority must be 0, 1 or 2");
        }
        let info_hash = handle.shared().info_hash.as_string();
        let prev_included: HashSet<usize> = match handle.only_files() {
            Some(v) => v.into_iter().collect(),
            None => (0..file_count).collect(),
        };
        let mut included = prev_included.clone();
        let mut any_prioritized = false;
        for &(file_idx, priority) in updates {
            if priority == 0 {
                included.remove(&file_idx);
            } else {
                included.insert(file_idx);
                any_prioritized = true;
            }
        }
        anyhow::ensure!(!included.is_empty(), "at least one file must stay selected");
        let changed_included = included != prev_included;
        {
            let mut map = self.file_priorities.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(info_hash.clone()).or_default();
            for &(file_idx, priority) in updates {
                if priority == 2 {
                    entry.insert(file_idx, 2);
                } else {
                    entry.remove(&file_idx);
                }
            }
            if entry.is_empty() {
                map.remove(&info_hash);
            }
        }
        self.save_priorities();
        if changed_included {
            self.session.update_only_files(&handle, &included).await?;
            self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            if any_prioritized && matches!(handle.stats().state, TorrentStatsState::Paused) {
                self.session.unpause(&handle).await?;
                self.set_user_paused(&info_hash, false);
            }
        }
        self.apply_priorities(id).await?;
        Ok(())
    }

    /// Dosyayı indirme kümesine ekler (oynatmadan önce) veya kümeyi baştan belirler.
    pub async fn select_files(&self, id: usize, files: &[usize], replace: bool) -> anyhow::Result<()> {
        let handle = self.handle(id)?;
        handle.wait_until_initialized().await?;
        let file_count = handle.metadata.load_full().map(|m| m.file_infos.len()).unwrap_or(0);
        let prev_set: HashSet<usize> = match handle.only_files() {
            Some(v) => v.into_iter().collect(),
            None if !replace => return Ok(()),
            None => (0..file_count).collect(),
        };
        let mut set: HashSet<usize> = if replace { HashSet::new() } else { prev_set.clone() };
        let before = set.len();
        set.extend(files.iter().copied());
        if !replace && set.len() == before {
            return Ok(());
        }
        if set.is_empty() {
            anyhow::bail!("en az bir dosya seçilmeli");
        }
        let added_any = set.iter().any(|idx| !prev_set.contains(idx));
        self.session.update_only_files(&handle, &set).await?;
        self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        if added_any && matches!(handle.stats().state, TorrentStatsState::Paused) {
            self.session.unpause(&handle).await?;
            self.set_user_paused(&handle.shared().info_hash.as_string(), false);
        }
        if replace {
            let info_hash = handle.shared().info_hash.as_string();
            let removed = {
                let mut map = self.file_priorities.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = map.get_mut(&info_hash) {
                    let before = entry.len();
                    entry.retain(|idx, _| set.contains(idx));
                    let changed = entry.len() != before;
                    if entry.is_empty() {
                        map.remove(&info_hash);
                    }
                    changed
                } else {
                    false
                }
            };
            if removed {
                self.save_priorities();
            }
        }
        let b = self.buffering.clone();
        let _ = tokio::task::spawn_blocking(move || b.reset_selection(id)).await;
        Ok(())
    }

    pub fn handle(&self, id: usize) -> anyhow::Result<Arc<ManagedTorrent>> {
        self.session
            .get(librqbit::api::TorrentIdOrHash::Id(id))
            .context("torrent bulunamadı")
    }

    pub fn peers(&self, id: usize) -> anyhow::Result<Vec<PeerView>> {
        let h = self.handle(id)?;
        let Some(live) = h.live() else { return Ok(Vec::new()) };
        let total = h.metadata.load().as_ref().map_or(0, |m| m.lengths().total_pieces() as usize);
        let mut peers: Vec<_> = live.per_peer_stats_snapshot(Default::default()).peers.into_iter()
            .map(|(address, p)| PeerView {
                address,
                client: p.client_name.map(|s| s.chars().filter(|c| !c.is_control()).take(96).collect()),
                transport: p.conn_kind.map(|k| k.to_string()),
                interested: p.interested,
                progress: p.pieces.filter(|_| total > 0).map(|n| n.min(total) as f64 / total as f64),
                downloaded: p.counters.fetched_bytes,
                uploaded: p.counters.uploaded_bytes,
            }).collect();
        peers.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        Ok(peers)
    }

    pub fn trackers(&self, id: usize) -> anyhow::Result<Vec<String>> {
        let mut urls: Vec<_> = self.handle(id)?.shared().trackers.read().iter().map(ToString::to_string).collect();
        urls.sort_unstable();
        Ok(urls)
    }

    pub fn is_private(&self, id: usize) -> bool {
        self.handle(id)
            .ok()
            .and_then(|h| h.with_metadata(|m| m.info.info().private).ok())
            .unwrap_or(false)
    }

    pub fn dht_enabled(&self) -> bool {
        self.session.has_dht()
    }

    pub fn reannounce(&self, id: usize) -> anyhow::Result<()> {
        let h = self.handle(id)?;
        self.session.reannounce(&h)
    }

    pub async fn add_trackers(&self, id: usize, urls: &[String]) -> anyhow::Result<usize> {
        let h = self.handle(id)?;
        self.session.add_tracker_strings(&h, urls).await
    }

    pub fn terminal_ids(&self) -> Vec<(usize, String, bool)> {
        self.session.with_torrents(|it| {
            let mut out = Vec::new();
            for (id, h) in it {
                let st = h.stats();
                let fin = is_all_included_finished(h, &st);
                if fin || matches!(st.state, TorrentStatsState::Error) {
                    out.push((id, h.info_hash().as_string(), fin));
                }
            }
            out
        })
    }

    pub fn active_download_count(&self) -> usize {
        self.session.with_torrents(|it| {
            it.filter(|(_, h)| {
                let st = h.stats();
                matches!(st.state, TorrentStatsState::Live) && !is_all_included_finished(h, &st)
            })
            .count()
        })
    }

    pub(crate) fn seeding_snapshots(&self) -> Vec<(usize, String, bool, bool, u64, u64)> {
        self.session.with_torrents(|it| {
            it.map(|(id, h)| {
                let st = h.stats();
                let live = matches!(st.state, TorrentStatsState::Live);
                let fin = is_all_included_finished(h, &st);
                let hash = h.shared().info_hash.as_string();
                let uploaded = self.total_uploaded(&hash, st.uploaded_bytes);
                (id, hash, live, fin, uploaded, st.total_bytes)
            })
            .collect()
        })
    }

    pub fn piece_map_string(&self, id: usize, buckets: usize) -> Option<String> {
        if buckets == 0 {
            return Some(String::new());
        }
        let (bf, n) = librqbit::api::Api::new(self.session.clone(), None).api_dump_haves(librqbit::api::TorrentIdOrHash::Id(id)).ok()?;
        let n = n as usize;
        if n == 0 {
            return Some(String::new());
        }
        let b = buckets.min(n);
        let mut out = String::with_capacity(b);
        for i in 0..b {
            let from = i * n / b;
            let to = ((i + 1) * n / b).max(from + 1).min(n);
            let mut got = 0usize;
            for idx in from..to {
                if bf.get(idx).is_some_and(|v| *v) {
                    got += 1;
                }
            }
            out.push(char::from(b'0' + (got * 9 / (to - from)) as u8));
        }
        Some(out)
    }

    pub fn has_active_download(&self) -> bool {
        self.active_download_count() > 0
    }

    pub fn selected_file_paths_indexed(&self, id: usize) -> Vec<(usize, PathBuf)> {
        let Ok(h) = self.handle(id) else { return Vec::new() };
        let Some(meta) = h.metadata.load_full() else { return Vec::new() };
        let only = h.only_files();
        let base = h.output_folder().to_path_buf();
        meta.info
            .iter_file_details()
            .enumerate()
            .filter(|(idx, _)| only.as_ref().is_none_or(|o| o.contains(idx)))
            .filter_map(|(idx, d)| {
                let mut p = base.clone();
                for c in d.filename.iter_components() {
                    if !is_safe_torrent_segment(&c) {
                        return None;
                    }
                    p.push(&*c);
                }
                Some((idx, p))
            })
            .collect()
    }

    pub fn selected_file_paths(&self, id: usize) -> Vec<PathBuf> {
        self.selected_file_paths_indexed(id).into_iter().map(|(_, p)| p).collect()
    }

    pub fn set_missing_error(&self, id: usize, msg: String) {
        self.missing_errors.lock().unwrap_or_else(|e| e.into_inner()).insert(id, msg);
    }

    pub fn selected_real_file_paths_indexed(&self, id: usize) -> Vec<(usize, PathBuf)> {
        let Ok(h) = self.handle(id) else { return Vec::new() };
        let Some(meta) = h.metadata.load_full() else { return Vec::new() };
        let only = h.only_files();
        let base = h.output_folder().to_path_buf();
        meta.info
            .iter_file_details()
            .enumerate()
            .filter(|(idx, d)| {
                only.as_ref().is_none_or(|o| o.contains(idx))
                    && d.len > 0
                    && !meta.file_infos.get(*idx).is_some_and(|fi| fi.attrs.padding || fi.len == 0)
            })
            .filter_map(|(idx, d)| {
                let mut p = base.clone();
                for c in d.filename.iter_components() {
                    if !is_safe_torrent_segment(&c) {
                        return None;
                    }
                    p.push(&*c);
                }
                Some((idx, p))
            })
            .collect()
    }

    pub fn check_missing_files(&self) -> (Vec<(usize, String)>, Vec<usize>) {
        if self.storage != StorageMode::Disk {
            return (Vec::new(), Vec::new());
        }
        let live: Vec<(usize, String, PathBuf, bool, u64, Vec<u64>)> = self.session.with_torrents(|it| {
            let mut out = Vec::new();
            for (id, h) in it {
                let st = h.stats();
                if matches!(st.state, TorrentStatsState::Live) {
                    out.push((
                        id,
                        h.shared().info_hash.as_string(),
                        h.output_folder().to_path_buf(),
                        is_all_included_finished(h, &st),
                        st.progress_bytes,
                        st.file_progress.clone(),
                    ));
                }
            }
            out
        });
        let mut seeding_to_remove = Vec::new();
        let mut downloading_to_pause = Vec::new();
        for (id, hash, out_dir, finished, progress_bytes, file_progress) in live {
            let root_alive = out_dir.ancestors().last().is_some_and(Path::exists);
            if !root_alive {
                continue;
            }
            let paths = self.selected_real_file_paths_indexed(id);
            if paths.is_empty() {
                continue;
            }
            if finished {
                if paths.iter().any(|(_, p)| !p.exists()) {
                    seeding_to_remove.push((id, hash));
                }
            } else if progress_bytes > 0 {
                let missing_written = if file_progress.is_empty() {
                    paths.iter().all(|(_, p)| !p.exists())
                } else {
                    paths
                        .iter()
                        .any(|(idx, p)| file_progress.get(*idx).copied().unwrap_or(0) > 0 && !p.exists())
                };
                if missing_written {
                    downloading_to_pause.push(id);
                }
            }
        }
        (seeding_to_remove, downloading_to_pause)
    }

    pub fn list(&self) -> Vec<TorrentView> {
        let ids: Vec<usize> = self
            .session
            .with_torrents(|it| it.map(|(id, _)| id).collect());
        let mut out: Vec<TorrentView> = ids.into_iter().filter_map(|id| self.view(id, false)).collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }

    /// Which of the torrent's pieces are here (a progress bar's map); `None` before the torrent has its metadata.
    pub fn have_pieces(&self, id: usize) -> Option<Vec<bool>> {
        let (bf, n) = librqbit::api::Api::new(self.session.clone(), None).api_dump_haves(librqbit::api::TorrentIdOrHash::Id(id)).ok()?;
        Some((0..n as usize).map(|i| bf.get(i).map(|b| *b).unwrap_or(false)).collect())
    }

    pub fn view(&self, id: usize, with_files: bool) -> Option<TorrentView> {
        let h = self.handle(id).ok()?;
        let stats = h.stats();
        let shared = h.shared();
        let only = h.only_files().map(|indices| indices.into_iter().collect::<HashSet<_>>());
        let meta = h.metadata.load_full();

        let mut file_list: Vec<(usize, String, String, u64)> = Vec::new();
        if let Some(m) = meta.as_ref() {
            for (idx, d) in m.info.iter_file_details().enumerate() {
                let path = d.filename.to_string();
                let name = path
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&path)
                    .to_string();
                file_list.push((idx, name, path, d.len));
            }
        }
        let included = |idx: usize| only.as_ref().map(|o| o.contains(&idx)).unwrap_or(true);
        // Önce indirilenler arasından, yoksa tümünden ana video.
        let candidates = |only_included: bool| {
            file_list
                .iter()
                .filter(move |f| !only_included || included(f.0))
                .map(|f| (f.0, f.1.as_str(), f.3))
        };
        let main_file = media::main_video(candidates(true)).or_else(|| media::main_video(candidates(false)));
        let torrent_bytes = file_list.iter().map(|f| f.3).sum();

        let torrent_name = h.name().unwrap_or_else(|| shared.info_hash.as_string());
        // MKV başlığı yalnızca önbellekteyse kullanılır (burada ağ/okuma yapılmaz).
        let (display_title, year, quality) = match main_file.and_then(|f| file_list.iter().find(|x| x.0 == f)) {
            Some((idx, fname, _, _)) => {
                let mkv_title = self
                    .media_cache
                    .lock()
                    .unwrap()
                    .get(&(shared.info_hash.as_string(), *idx))
                    .and_then(|i| i.title.clone());
                crate::title::display_title(&torrent_name, fname, mkv_title.as_deref())
            }
            None => (torrent_name.clone(), None, None),
        };

        let (down, up, eta, peers, seen) = match &stats.live {
            Some(l) => (
                l.download_speed.mbps,
                l.upload_speed.mbps,
                l.time_remaining.as_ref().and_then(|t| {
                    serde_json::to_value(t)
                        .ok()
                        .and_then(|v| v.get("duration")?.get("secs")?.as_u64())
                }),
                l.snapshot.peer_stats.live,
                l.snapshot.peer_stats.seen,
            ),
            None => (0.0, 0.0, None, 0, 0),
        };
        let state = match stats.state {
            TorrentStatsState::Initializing { .. } => "initializing",
            TorrentStatsState::Live => "live",
            TorrentStatsState::Paused => "paused",
            TorrentStatsState::Error => "error",
        };

        let info_hash_str = shared.info_hash.as_string();
        let files = with_files.then(|| {
            file_list
                .iter()
                .map(|(idx, name, path, len)| {
                    let inc = included(*idx);
                    FileView {
                        idx: *idx,
                        name: name.clone(),
                        path: path.clone(),
                        len: *len,
                        progress: stats.file_progress.get(*idx).copied().unwrap_or(0),
                        included: inc,
                        kind: media::kind_of(name),
                        priority: self.file_priority(&info_hash_str, *idx, inc),
                    }
                })
                .collect()
        });

        let all_finished = is_all_included_finished(&h, &stats);
        let (added_at, finished_at) = self.times.lock().unwrap().get_mut(&id).map(|(added, finished)| {
            if all_finished { finished.get_or_insert_with(crate::history::now_unix); }
            else { *finished = None; }
            (Some(*added), *finished)
        }).unwrap_or_default();
        Some(TorrentView {
            id,
            info_hash: info_hash_str.clone(),
            name: torrent_name,
            state,
            error: stats
                .error
                .clone()
                .or_else(|| self.window_errors.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned())
                .or_else(|| self.missing_errors.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()),
            progress_bytes: stats.progress_bytes,
            total_bytes: stats.total_bytes,
            torrent_bytes,
            finished: all_finished,
            added_at, finished_at,
            uploaded: self.total_uploaded(&info_hash_str, stats.uploaded_bytes),
            down,
            up,
            eta,
            peers,
            seen_peers: seen,
            file_count: file_list.len(),
            main_file,
            output_folder: h.output_folder().to_string_lossy().into_owned(),
            files,
            display_title,
            year,
            quality,
        })
    }

    /// Kapsayıcı bilgisi (iz listesi, kodekler); torrent akışı üzerinden saf Rust okunur, önbelleğe alınır.
    pub async fn media_info(&self, id: usize, file: usize) -> anyhow::Result<Arc<crate::demux::MediaInfo>> {
        let h = self.handle(id)?;
        let key = (h.info_hash().as_string(), file);
        if let Some(i) = self.media_cache.lock().unwrap().get(&key) {
            return Ok(i.clone());
        }
        self.select_files(id, &[file], false).await?;
        let reader = tokio_util::io::SyncIoBridge::new(h.stream(file).await?);
        let info = tokio::time::timeout(
            Duration::from_secs(90),
            tokio::task::spawn_blocking(move || crate::audio::probe(reader)),
        )
        .await
        .context("kapsayıcı bilgisi zaman aşımına uğradı")???;
        let info = Arc::new(info);
        self.media_cache.lock().unwrap().insert(key, info.clone());
        Ok(info)
    }

    /// Ses izi başına Atmos durumu (iz numarası -> durum), bit akışından tespit edilir.
    ///
    /// Asla engellemez: sonuçlar önbellekten döner; kesin olmayan izler `Unknown` kalır ve arka
    /// planda taranır (varsayılan ses izi önce, sonra diğerleri). Tarama yalnızca diskte doğrulanmış
    /// baytları okur (bitfield + Window kipinde parça deposu); eksik bayt bloklamaz, hata verir ve
    /// iz `Unknown` kalır, hiçbir parça indirtilmez. Önce dosya başından, olmazsa oynatma
    /// konumundan (Window kipinde/geçmişten devamda baş tahliye edilmiş olabilir) denenir.
    /// Kesin sonuçlar (info hash, dosya) başına kalıcıdır; `Unknown` olanlar artan aralıklarla ve
    /// artan paket sayısıyla yeniden denenir, oynatma konumu değişince sayaç sıfırlanır. Tarama
    /// zaman sınırlıdır ve torrent kapanınca iptal edilir. Kapsayıcı bilgisi henüz yoksa boş harita
    /// döner ve onu da arka planda getirir.
    pub fn atmos(self: &Arc<Self>, id: usize, file: usize) -> HashMap<u64, crate::atmos::AtmosState> {
        use crate::atmos::AtmosState;
        let Ok(h) = self.handle(id) else { return HashMap::new() };
        let key = (h.info_hash().as_string(), file);
        let info = self.media_cache.lock().unwrap().get(&key).cloned();
        let states = info.as_ref().map(|i| self.atmos_cache.states(&key, &i.tracks)).unwrap_or_default();
        let unresolved = info.is_none() || states.values().any(|s| *s == AtmosState::Unknown);
        if unresolved && tokio::runtime::Handle::try_current().is_ok() {
            let pos = self.buffering.playhead_secs(id, file).unwrap_or(0.0);
            if let Some(ticket) = self.atmos_cache.try_begin(&key, Instant::now(), ATMOS_RETRY_GAP, pos) {
                let me = self.clone();
                tokio::spawn(async move { me.atmos_scan(id, file, key, ticket, pos).await });
            }
        }
        states
    }

    async fn atmos_scan(self: Arc<Self>, id: usize, file: usize, key: crate::atmos::CacheKey, ticket: crate::atmos::ScanTicket, pos: f64) {
        use crate::atmos::{HaveReader, ReadSeek, ScanGuard, ScanParams};
        let _end = ScanGuard::new(&self.atmos_cache, &key); // scanning her yolda temizlenir
        let prepared = async {
            let info = self.media_info(id, file).await?;
            let h = self.handle(id)?;
            let layout = Arc::new(crate::buffer::Layout::read(&self.session, &h, id, file)?);
            let store = (self.storage == StorageMode::Window).then(|| self.window.store(&key.0)).flatten();
            let path = self.file_path(id, file);
            anyhow::Ok((info, layout, store, path))
        };
        let (info, layout, store, path) = match prepared.await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("atmos taraması hazırlanamadı: {e:#}");
                return;
            }
        };
        if ticket.cancel.load(Ordering::Relaxed) {
            return;
        }
        let len = layout.len;
        let open = |cancel: &Arc<std::sync::atomic::AtomicBool>| -> Option<HaveReader<Box<dyn ReadSeek>>> {
            let inner: Box<dyn ReadSeek> = match &store {
                Some(s) => Box::new(crate::window_policy::StoreReader::new(s.clone(), file, len)),
                None => Box::new(std::fs::File::open(path.as_ref()?).ok()?),
            };
            let l = layout.clone();
            Some(HaveReader::new(inner, len, cancel.clone(), Box::new(move |a, b| l.has_range(a, b))))
        };
        // Oynatma konumu bilinen yerdeyse önce orası (veri kesin orada), sonra baş.
        let starts = if pos > 1.0 { vec![pos, 0.0] } else { vec![0.0] };
        let params = ScanParams {
            starts,
            max_packets: crate::atmos::DEFAULT_MAX_PACKETS << ticket.attempt.min(4),
            timeout: ATMOS_SCAN_TIMEOUT,
        };
        crate::atmos::run_scan(&self.atmos_cache, &key, self.atmos_cache.pending(&key, &info.tracks), &params, ticket.cancel, open).await;
    }

    pub async fn probe(&self, id: usize, file: usize) -> anyhow::Result<serde_json::Value> {
        let len = self
            .view(id, true)
            .and_then(|v| v.files)
            .and_then(|f| f.into_iter().find(|x| x.idx == file).map(|x| x.len))
            .unwrap_or(0);
        Ok(crate::audio::info_json(&*self.media_info(id, file).await?, len))
    }

    /// Tanılama özeti (`GET /api/diag`): pencere baytları, torrent başına durum, motor bilgisi.
    /// `data_dir_bytes` (özyinelemeli klasör boyutu) async çalışma zamanını tıkamamak için
    /// engelleyici iş parçacığında hesaplanır.
    pub async fn diag(&self) -> serde_json::Value {
        let mut total = 0u64;
        let mut per = Vec::new();
        for v in self.list() {
            let store = (self.storage == StorageMode::Window).then(|| self.window.store(&v.info_hash)).flatten();
            let (window_bytes, pieces_kept, keep_ranges) = match &store {
                Some(s) => (s.bytes_on_disk(), s.pieces_on_disk(), s.keep_range_count()),
                None => (0, 0, 0),
            };
            total += window_bytes;
            let playhead = v.main_file.and_then(|f| self.buffering.playhead_secs(v.id, f));
            per.push(serde_json::json!({
                "id": v.id,
                "name": v.name,
                "window_bytes": window_bytes,
                "pieces_kept": pieces_kept,
                "peers": v.peers,
                "down": v.down,
                "up": v.up,
                "state": v.state,
                "playhead_secs": playhead,
                "keep_alive_ranges": keep_ranges,
            }));
        }
        let dir = self.data_dir.clone();
        let data_dir_bytes = tokio::task::spawn_blocking(move || dir_size(&dir)).await.unwrap_or(0);
        serde_json::json!({
            "window_bytes_total": total,
            "per_torrent": per,
            "engine": {
                "version": env!("CARGO_PKG_VERSION"),
                "storage_mode": match self.storage { StorageMode::Window => "window", StorageMode::Disk => "disk" },
                "port": self.port.get().copied(),
                "data_dir_bytes": data_dir_bytes,
            },
            // Son 30 HLS segment üretimi (tür, süre, veri bekleme, CPU payı, bayt); eski istemciler yok sayar.
            "hls_recent": self.hls.recent_metrics(),
        })
    }

    /// İndirme klasörünün bulunduğu diskte kullanılabilir alan.
    pub fn disk(&self) -> serde_json::Value {
        Self::disk_for(&self.settings().download_dir)
    }

    /// The server's default folder can differ from the saved torrent folder.
    pub fn disk_for(dir: &Path) -> serde_json::Value {
        let stats = fs4::statvfs(dir).ok();
        serde_json::json!({
            "free": stats.as_ref().map(|s| s.available_space()),
            "total": stats.as_ref().map(|s| s.total_space()),
            "drive": dir.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()),
        })
    }

    /// Torrent'i kaldırır; dosyalar da silinecekse diskten gerçekten gittiğini doğrular ve
    /// boşalan alanı ölçer. Başka bir programın kilitlediği dosyalar arka planda yeniden denenir.
    pub async fn remove(self: &Arc<Self>, id: usize, delete_files: bool) -> anyhow::Result<serde_json::Value> {
        let view = self.view(id, true).context("torrent bulunamadı")?;
        let paths: Vec<PathBuf> = if delete_files {
            self.selected_file_paths(id).into_iter().filter(|p| p.exists()).collect()
        } else {
            Vec::new()
        };
        let root = PathBuf::from(&view.output_folder);
        let download_dir = self.settings().download_dir;
        let before = fs4::available_space(&download_dir).unwrap_or(0);

        self.buffering.stop_torrent(id);
        self.held.lock().unwrap().remove(&id);
        self.resolved.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, v| *v != id);
        if self.file_priorities.lock().unwrap_or_else(|e| e.into_inner()).remove(&view.info_hash).is_some() {
            self.save_priorities();
        }
        if self.sequential_torrents.lock().unwrap_or_else(|e| e.into_inner()).remove(&view.info_hash) {
            self.save_sequential();
        }
        self.forget_uploaded(&view.info_hash);
        self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.settle_locks.lock().unwrap().remove(&id);
        self.adopted.lock().unwrap().remove(&id);
        self.set_user_paused(&view.info_hash, false);
        self.window_errors.lock().unwrap().remove(&id);
        self.missing_errors.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.adopt_started.lock().unwrap().remove(&id);
        self.atmos_cache.cancel_hash(&view.info_hash);
        self.hls.invalidate(id);
        self.media_cache.lock().unwrap().retain(|(hash, _), _| *hash != view.info_hash);
        self.session
            .delete(librqbit::api::TorrentIdOrHash::Id(id), delete_files)
            .await?;
        self.times.lock().unwrap().remove(&id);
        self.forget_source(&view.info_hash);

        let info_hash_clean = view.info_hash.clone();
        let root_bg = root.clone();
        let download_dir_bg = download_dir.clone();
        let leftover = tokio::task::spawn_blocking(move || {
            let mut leftover = Vec::new();
            for p in &paths {
                if p.exists() && std::fs::remove_file(p).is_err() && p.exists() {
                    leftover.push(p.clone());
                }
            }
            let unwanted_root = root_bg.join(".hd-unwanted");
            let unwanted_dir = unwanted_root.join(&info_hash_clean);
            if unwanted_dir.is_dir() {
                let _ = std::fs::remove_dir_all(&unwanted_dir);
            }
            if unwanted_root.is_dir() && std::fs::read_dir(&unwanted_root).is_ok_and(|mut it| it.next().is_none()) {
                let _ = std::fs::remove_dir(&unwanted_root);
            }
            if delete_files && root_bg != download_dir_bg && root_bg.starts_with(&download_dir_bg) {
                let _ = remove_empty_dirs(&root_bg);
            }
            leftover
        })
        .await
        .unwrap_or_default();
        if !leftover.is_empty() {
            let left = leftover.clone();
            tokio::spawn(async move {
                // Kilit (oynatıcı, antivirüs taraması) kalkınca silinir: 10 dakika boyunca dene.
                let mut left = left;
                for _ in 0..120 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    left.retain(|p| p.exists() && std::fs::remove_file(p).is_err() && p.exists());
                    if left.is_empty() {
                        break;
                    }
                }
                if !left.is_empty() {
                    tracing::warn!("silinemeyen dosyalar: {left:?}");
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = fs4::available_space(&download_dir).unwrap_or(0);
        Ok(serde_json::json!({
            "deleted_files": delete_files,
            "expected_bytes": view.progress_bytes,
            "freed_bytes": after.saturating_sub(before),
            "leftover": leftover.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "disk": self.disk(),
        }))
    }


    // ---------- film yaşam döngüsü ----------

    fn record_source(&self, id: usize, source: &AddSource) {
        if let Ok(h) = self.handle(id) {
            let mut g = self.sources.lock().unwrap();
            g.insert(h.info_hash().as_string(), source.history_source());
            // Yeniden açılışta .torrent ile eklenen torrent'in gerçek kaynağı kaybolmasın.
            self.save_sources(&g);
        }
    }

    fn save_sources(&self, g: &HashMap<String, String>) {
        match serde_json::to_vec(g) {
            Ok(b) => {
                if let Err(e) = crate::history::write_atomic(&self.data_dir.join("sources.json"), &b) {
                    tracing::warn!("sources.json yazılamadı: {e}");
                }
            }
            Err(e) => tracing::warn!("sources.json serileştirilemedi: {e}"),
        }
    }

    /// Kaynak kaydını siler (geçmiş kendi kaynağını tutar). Torrent hâlâ oturumdaysa dokunmaz.
    pub(crate) fn forget_source(&self, hash: &str) {
        let live = self
            .session
            .with_torrents(|it| it.map(|(_, t)| t.info_hash().as_string()).any(|h| h == hash));
        if live {
            return;
        }
        let mut g = self.sources.lock().unwrap();
        if g.remove(hash).is_some() {
            self.save_sources(&g);
        }
    }

    /// Geçmişten girişi siler ve artık gereksiz kaynak kaydını temizler.
    pub fn history_remove(&self, hash: &str) {
        self.history.remove(hash);
        self.forget_source(hash);
    }

    fn set_user_paused(&self, hash: &str, paused: bool) {
        let mut g = self.user_paused.lock().unwrap();
        let changed = if paused { g.insert(hash.to_string()) } else { g.remove(hash) };
        if changed {
            match serde_json::to_vec(&g.iter().collect::<Vec<_>>()) {
                Ok(b) => {
                    if let Err(e) = crate::history::write_atomic(&self.data_dir.join("paused.json"), &b) {
                        tracing::warn!("paused.json yazılamadı: {e}");
                    }
                }
                Err(e) => tracing::warn!("paused.json serileştirilemedi: {e}"),
            }
        }
    }

    pub fn set_rates(&self, down: u32, up: u32) {
        use std::num::NonZeroU32;
        let limits = &self.session.ratelimits;
        // Replacing a quota also refills its burst allowance.
        if limits.get_download_bps() != NonZeroU32::new(down) {
            limits.set_download_bps(NonZeroU32::new(down));
        }
        if limits.get_upload_bps() != NonZeroU32::new(up) {
            limits.set_upload_bps(NonZeroU32::new(up));
        }
    }

    pub fn limit_download(&self, id: usize, rate: u32) -> anyhow::Result<()> {
        let handle = self.handle(id)?;
        let limits = &handle.shared().ratelimits;
        let value = std::num::NonZeroU32::new(rate);
        if limits.get_download_bps() != value { limits.set_download_bps(value); }
        Ok(())
    }

    /// Kullanıcı duraklatması: kalıcı olarak hatırlanır (yeniden açılışta duraklatılmış kalır).
    pub async fn pause_torrent(&self, id: usize) -> anyhow::Result<()> {
        let h = self.handle(id)?;
        let was_live = matches!(h.stats().state, TorrentStatsState::Live);
        let cur = h.stats().uploaded_bytes;
        self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.set_user_paused(&h.info_hash().as_string(), true);
        if !h.is_paused() {
            self.session.pause(&h).await?;
        }
        if was_live && cur > 0 {
            let hash = h.shared().info_hash.as_string();
            {
                let mut base = self.uploaded_base.lock().unwrap_or_else(|e| e.into_inner());
                let entry = base.entry(hash).or_insert(0);
                *entry = entry.saturating_add(cur);
            }
            self.save_uploaded();
        }
        Ok(())
    }

    /// Kullanıcı başlatması. Pencere hazırlanırken (tutulan torrent) başlatılamaz.
    pub async fn start_torrent(&self, id: usize) -> anyhow::Result<()> {
        let h = self.handle(id)?;
        if let Some(msg) = self.window_blocked(id) {
            anyhow::bail!(msg);
        }
        if self.storage == StorageMode::Disk
            && self.missing_errors.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&id)
        {
            let fp = h.stats().file_progress;
            let paths = self.selected_real_file_paths_indexed(id);
            let still_missing = if fp.is_empty() {
                !paths.is_empty() && paths.iter().all(|(_, p)| !p.exists())
            } else {
                paths
                    .iter()
                    .any(|(idx, p)| fp.get(*idx).copied().unwrap_or(0) > 0 && !p.exists())
            };
            if still_missing {
                anyhow::bail!("Download files are still missing on disk. Restore them or remove and re-add the torrent.");
            }
        }
        self.set_user_paused(&h.info_hash().as_string(), false);
        self.missing_errors.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.session.unpause(&h).await?;
        self.last_priority_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.last_sequential_window.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let _ = self.apply_priorities(id).await;
        Ok(())
    }

    /// Oynatma konumu bildirimi: geçmişi günceller ve tamponlama playhead'ini taşır.
    pub async fn position(&self, id: usize, u: PositionUpdate) -> anyhow::Result<()> {
        let h = self.handle(id)?;
        let hash = h.info_hash().as_string();
        let prev = self.history.get(&hash);
        // Alan JSON'da yoksa kayıtlı değer korunur; açık `null` temizler.
        let duration_secs = u.duration_secs.or(prev.as_ref().and_then(|p| p.duration_secs));
        let audio_track = u.audio_track.unwrap_or(prev.as_ref().and_then(|p| p.audio_track));
        let subtitle_track = u.subtitle_track.unwrap_or(prev.as_ref().and_then(|p| p.subtitle_track));
        self.history.upsert(HistoryEntry {
            info_hash: hash.clone(),
            name: h.name().unwrap_or_else(|| hash.clone()),
            source: self.source_for(&hash),
            file: u.file,
            position_secs: u.secs.max(0.0),
            duration_secs,
            audio_track,
            subtitle_track,
            updated_unix: crate::history::now_unix(),
        });
        let bitrate = self.buffering.known_bitrate(id, u.file);
        self.buffering
            .report(&self.session, h, id, u.file, u.secs.max(0.0), duration_secs, bitrate, 0)?;
        Ok(())
    }

    fn source_for(&self, hash: &str) -> String {
        self.sources
            .lock()
            .unwrap()
            .get(hash)
            .cloned()
            .or_else(|| self.history.get(hash).map(|e| e.source))
            .unwrap_or_else(|| format!("magnet:?xt=urn:btih:{hash}"))
    }

    /// Filmi kapatır: geçmişte girişi garanti eder, torrenti oturumdan çıkarır. Window kipinde
    /// `window/<info_hash>/` silinir. Disk kipinde (masaüstü) indirilen dosyalara DOKUNULMAZ:
    /// yalnızca torrent durdurulup oturumdan çıkarılır.
    pub async fn close(self: &Arc<Self>, id: usize) -> anyhow::Result<()> {
        let h = self.handle(id)?;
        let hash = h.info_hash().as_string();
        if self.history.get(&hash).is_none() {
            let main = self.view(id, false).and_then(|v| v.main_file).unwrap_or(0);
            self.history.upsert(HistoryEntry {
                info_hash: hash.clone(),
                name: h.name().unwrap_or_else(|| hash.clone()),
                source: self.source_for(&hash),
                file: main,
                position_secs: 0.0,
                duration_secs: None,
                audio_track: None,
                subtitle_track: None,
                updated_unix: crate::history::now_unix(),
            });
        }
        self.buffering.stop_torrent(id);
        self.held.lock().unwrap().remove(&id);
        self.settle_locks.lock().unwrap().remove(&id);
        self.adopted.lock().unwrap().remove(&id);
        self.set_user_paused(&hash, false);
        self.window_errors.lock().unwrap().remove(&id);
        self.adopt_started.lock().unwrap().remove(&id);
        self.atmos_cache.cancel_hash(&hash);
        self.hls.invalidate(id);
        self.media_cache.lock().unwrap().retain(|(k, _), _| *k != hash);
        self.session.delete(librqbit::api::TorrentIdOrHash::Id(id), false).await?;
        drop(h);
        // Geçmiş girişi kendi kaynağını tutar; sources.json'daki kayıt artık gereksiz.
        self.forget_source(&hash);
        if self.storage == StorageMode::Window {
            // Uçuştaki bir yazma klasörü kısa süre meşgul edebilir: birkaç kez dene.
            let dir = self.window.root().join(&hash);
            for _ in 0..20 {
                self.window.remove(&hash);
                if !dir.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if dir.exists() {
                tracing::warn!("pencere klasörü silinemedi: {dir:?}");
            }
        }
        Ok(())
    }

    /// Oynatma konumunu `range`e taşır ve pencereyi bir sonraki tick'i beklemeden uygular
    /// (pencerenin dışına geri/ileri sarma). Disk kipinde no-op.
    pub async fn ensure_range(&self, id: usize, file: usize, range: Range<u64>) -> anyhow::Result<()> {
        if self.storage != StorageMode::Window {
            return Ok(());
        }
        let h = self.handle(id)?;
        self.buffering.ensure_range(&self.session, h, id, file, range).await
    }

    /// Dosyanın diskteki yolu (klasörde göster / harici oynatıcı için).
    pub fn file_path(&self, id: usize, file: usize) -> Option<PathBuf> {
        let h = self.handle(id).ok()?;
        let meta = h.metadata.load_full()?;
        let d = meta.info.iter_file_details().nth(file)?;
        let mut p = h.output_folder().to_path_buf();
        for c in d.filename.iter_components() {
            if !is_safe_torrent_segment(&c) {
                return None;
            }
            p.push(&*c);
        }
        Some(p)
    }

    pub fn file_name(&self, id: usize, file: usize) -> Option<String> {
        let h = self.handle(id).ok()?;
        let meta = h.metadata.load_full()?;
        let d = meta.info.iter_file_details().nth(file)?;
        let s = d.filename.to_string();
        Some(s.rsplit(['/', '\\']).next().unwrap_or(&s).to_string())
    }
}

fn is_safe_torrent_segment(seg: &str) -> bool {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.ends_with(['.', ' '])
        || seg.chars().any(|c| c.is_control() || matches!(c, ':' | '/' | '\\'))
    {
        return false;
    }
    let first = seg.split('.').next().unwrap_or(seg).trim_end().to_ascii_uppercase();
    !(matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (first.len() == 4
            && (first.starts_with("COM") || first.starts_with("LPT"))
            && first.as_bytes()[3].is_ascii_digit()))
}

fn is_all_included_finished(h: &ManagedTorrent, st: &librqbit::TorrentStats) -> bool {
    if !st.finished {
        return false;
    }
    let only = h.only_files();
    let Some(meta) = h.metadata.load_full() else {
        return true;
    };
    meta.file_infos.iter().enumerate().all(|(idx, fi)| {
        let included = only.as_ref().is_none_or(|o| o.contains(&idx));
        !included || st.file_progress.get(idx).copied().unwrap_or(0) >= fi.len
    })
}

fn should_slide_sequential_window(range_start: usize, win_end: usize, window_pieces: usize, have: &[bool]) -> bool {
    if window_pieces == 0 || range_start >= win_end {
        return true;
    }
    let remaining = (range_start..win_end.min(have.len()))
        .filter(|&p| !have[p])
        .count();
    remaining <= window_pieces / 2
}

fn compute_sequential_mask_with_window(
    total_pieces: usize,
    piece_len: u64,
    files: &[(u64, u64)],
    have: &[bool],
) -> (Vec<bool>, Option<(usize, usize, usize)>) {
    let mut selected = vec![false; total_pieces];
    if total_pieces == 0 || piece_len == 0 {
        return (selected, None);
    }
    for (p, slot) in selected.iter_mut().enumerate() {
        if have.get(p).copied().unwrap_or(false) {
            *slot = true;
        }
    }
    let window_pieces = ((16 * 1024 * 1024) / piece_len).clamp(8, 32) as usize;
    let mut active_win = None;
    for &(offset, len) in files {
        if len == 0 {
            continue;
        }
        let first = (offset / piece_len) as usize;
        let last = ((offset + len).div_ceil(piece_len).max(first as u64 + 1) as usize).min(total_pieces);
        let range_start = first.min(total_pieces);
        if range_start >= last {
            continue;
        }
        let has_missing = (range_start..last).any(|p| !have.get(p).copied().unwrap_or(false));
        if !has_missing {
            continue;
        }
        for p in range_start..range_start.saturating_add(2).min(last) {
            selected[p] = true;
        }
        for p in last.saturating_sub(2).max(range_start)..last {
            selected[p] = true;
        }
        let mut added = 0usize;
        let mut win_end = range_start;
        for p in range_start..last {
            if !have.get(p).copied().unwrap_or(false) && !selected[p] {
                selected[p] = true;
                added += 1;
                win_end = p + 1;
                if added >= window_pieces {
                    break;
                }
            }
        }
        if added > 0 {
            active_win = Some((range_start, win_end, added));
        }
        break;
    }
    (selected, active_win)
}

#[cfg(test)]
mod sequential_tests {
    use super::{compute_sequential_mask_with_window, should_slide_sequential_window};

    #[test]
    fn sequential_mask_selects_first_last_and_advances_across_files() {
        let mb = 1024 * 1024u64;
        let files = [(0, 20 * mb), (20 * mb, 20 * mb)];
        let have = vec![false; 40];
        let (mask, _) = compute_sequential_mask_with_window(40, mb, &files, &have);
        assert!(mask[0] && mask[1]);
        assert!(mask[18] && mask[19]);
        assert!(mask[2..18].iter().all(|&b| b));
        assert!(mask[20..40].iter().all(|&b| !b));

        let mut have2 = vec![false; 40];
        for slot in &mut have2[0..20] {
            *slot = true;
        }
        let (mask2, _) = compute_sequential_mask_with_window(40, mb, &files, &have2);
        assert!(mask2[0..20].iter().all(|&b| b));
        assert!(mask2[20] && mask2[21]);
        assert!(mask2[38] && mask2[39]);
        assert!(mask2[22..38].iter().all(|&b| b));
    }

    #[test]
    fn sequential_window_hysteresis_waits_until_half_done() {
        let mut have = vec![false; 32];
        assert!(!should_slide_sequential_window(2, 18, 16, &have));
        for slot in &mut have[2..9] {
            *slot = true;
        }
        assert!(!should_slide_sequential_window(2, 18, 16, &have));
        have[9] = true;
        assert!(should_slide_sequential_window(2, 18, 16, &have));
    }
}

/// Klasör ağacındaki dosyaların toplam baytı (sembolik bağlara girmez).
fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.filter_map(|e| e.ok())
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Klasör ağacında yalnızca boş klasörleri siler (dosya içeren hiçbir şeye dokunmaz).
fn remove_empty_dirs(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            let _ = remove_empty_dirs(&p);
        }
    }
    std::fs::remove_dir(dir)
}

fn friendly_error(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    if s.contains("not a valid magnet") || s.contains("error decoding torrent") {
        "Invalid magnet link or torrent file.".into()
    } else if s.contains("no known way to resolve peers") {
        "No peers found. The link has no tracker and DHT is off.".into()
    } else {
        s
    }
}

/// Eklenecek kaynak: magnet / http(s) .torrent adresi ya da dosya içeriği.
#[derive(Clone)]
pub enum AddSource {
    Url(String),
    Bytes { name: String, data: Bytes },
}

impl AddSource {
    fn to_add(&self) -> AddTorrent<'static> {
        match self {
            AddSource::Url(u) => AddTorrent::from_url(u.clone()),
            AddSource::Bytes { data, .. } => AddTorrent::from_bytes(data.clone()),
        }
    }

    /// Geçmişe yazılacak kaynak: magnet/adres olduğu gibi, .torrent ise base64.
    fn history_source(&self) -> String {
        use base64::Engine as _;
        match self {
            AddSource::Url(u) => u.clone(),
            AddSource::Bytes { data, .. } => base64::engine::general_purpose::STANDARD.encode(data),
        }
    }

    fn display_name(&self) -> String {
        match self {
            AddSource::Url(u) if u.starts_with("magnet:") => u
                .split(['?', '&'])
                .find_map(|kv| kv.strip_prefix("dn="))
                .map(|dn| percent_decode(&dn.replace('+', " ")))
                .unwrap_or_else(|| "Magnet link".into()),
            AddSource::Url(u) => u.rsplit('/').next().unwrap_or(u).to_string(),
            AddSource::Bytes { name, .. } => name.clone(),
        }
    }

    /// Komut satırı / ikinci örnekten gelen argüman: magnet, adres, bilgi özeti veya dosya yolu.
    pub fn from_arg(arg: &str) -> anyhow::Result<Self> {
        let arg = arg.trim().trim_matches('"');
        let lower = arg.to_ascii_lowercase();
        if lower.starts_with("magnet:") || lower.starts_with("http://") || lower.starts_with("https://") {
            return Ok(Self::Url(arg.to_string()));
        }
        if arg.len() == 40 && arg.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(Self::Url(format!("magnet:?xt=urn:btih:{arg}")));
        }
        let path = Path::new(arg);
        let data = std::fs::read(path).with_context(|| format!("dosya okunamadı: {arg}"))?;
        Ok(Self::Bytes {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| arg.into()),
            data: data.into(),
        })
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Yoksa `None`, açık `null` ise `Some(None)`, değer varsa `Some(Some(v))`.
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// `POST /api/torrents/{id}/position` gövdesi. İz alanları: yok = kayıtlı seçimi koru,
/// `null` = temizle, sayı = ayarla.
#[derive(Debug, Clone, Deserialize)]
pub struct PositionUpdate {
    pub file: usize,
    pub secs: f64,
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default, deserialize_with = "double_option")]
    pub audio_track: Option<Option<u64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub subtitle_track: Option<Option<u64>>,
}
