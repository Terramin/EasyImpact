//! Настройки и профили HoYoLAB: связка Slint-глоб MO AccountApi/SettingsApi
//! с хранилищем профилей, палитрой, синхронизацией и резервными копиями.

use std::{
    cell::RefCell,
    collections::HashSet,
    fs,
    path::PathBuf,
    rc::Rc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::Receiver;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    account::{self, AccountManager},
    achievements::AchievementsController,
    backup,
    hoyolab_user::{self, ApiError, MarkPoint, UserInfo},
    map_controller::MapController,
    AccountApi, AppWindow, ProfileEntry, SettingsApi, Theme,
};

const PALETTE_COUNT: i32 = 4;

// ── Настройки интерфейса ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiSettings {
    #[serde(default)]
    pub theme: i32,
    #[serde(default = "default_true")]
    pub ru: bool,
}

fn default_true() -> bool {
    true
}

impl Default for UiSettings {
    fn default() -> Self {
        Self { theme: 0, ru: true }
    }
}

fn global_settings_path() -> PathBuf {
    account::base_dir().join("ui.json")
}

fn profile_settings_path() -> PathBuf {
    account::user_data_dir().join("settings.json")
}

fn load_settings(path: &PathBuf) -> Option<UiSettings> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn save_settings_file(path: &PathBuf, settings: UiSettings) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&settings) {
        let _ = fs::write(path, bytes);
    }
}

// ── Состояние синхронизации профиля ────────────────────────────────────────

#[derive(Default, Serialize, Deserialize)]
struct SyncState {
    #[serde(default)]
    baseline: Option<Vec<i64>>,
    #[serde(default)]
    last_sync: u64,
    #[serde(default)]
    last_kind: String,
}

impl SyncState {
    fn baseline_set(&self) -> Option<HashSet<i64>> {
        self.baseline
            .as_ref()
            .map(|ids| ids.iter().copied().collect())
    }

    fn set_baseline(&mut self, ids: &HashSet<i64>) {
        let mut sorted: Vec<i64> = ids.iter().copied().collect();
        sorted.sort_unstable();
        self.baseline = Some(sorted);
    }
}

fn sync_state_path() -> PathBuf {
    account::user_data_dir().join("hoyolab_sync.json")
}

fn load_sync_state() -> SyncState {
    fs::read(sync_state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_sync_state(state: &SyncState) {
    let path = sync_state_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let _ = fs::write(path, bytes);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ── Фоновые задачи ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncKind {
    Pull,
    Push,
    Refresh,
}

enum SyncPayload {
    Pull(Vec<MarkPoint>),
    Push,
    User(UserInfo),
}

// ── Контроллер ─────────────────────────────────────────────────────────────

pub struct SettingsController {
    ui: slint::Weak<AppWindow>,
    accounts: Rc<RefCell<AccountManager>>,
    map: Rc<RefCell<MapController>>,
    achievements: Rc<RefCell<AchievementsController>>,

    current: UiSettings,

    auth_rx: Option<Receiver<Result<UserInfo, ApiError>>>,
    pending_cookie: Option<String>,

    sync_rx: Option<Receiver<Result<SyncPayload, ApiError>>>,
    pending_push_local: Option<HashSet<i64>>,
}

impl SettingsController {
    pub fn new(
        ui: slint::Weak<AppWindow>,
        accounts: Rc<RefCell<AccountManager>>,
        map: Rc<RefCell<MapController>>,
        achievements: Rc<RefCell<AchievementsController>>,
    ) -> Self {
        Self {
            ui,
            accounts,
            map,
            achievements,
            current: UiSettings::default(),
            auth_rx: None,
            pending_cookie: None,
            sync_rx: None,
            pending_push_local: None,
        }
    }

    fn ru(&self) -> bool {
        self.current.ru
    }

    fn tr(&self, ru: &str, en: &str) -> String {
        if self.ru() {
            ru.to_string()
        } else {
            en.to_string()
        }
    }

    /// Загрузить сохранённые настройки и заполнить UI.
    pub fn init(&mut self) {
        let global = load_settings(&global_settings_path()).unwrap_or_default();
        self.current = global;

        if self.accounts.borrow().active_profile().is_some() {
            if let Some(settings) = load_settings(&profile_settings_path()) {
                self.current = settings;
            }
        }

        self.apply_all();
        self.refresh_ui();
        self.update_sync_hint();
    }

    fn apply_all(&mut self) {
        let settings = self.current;
        self.apply_palette(settings.theme);
        self.apply_language(settings.ru);
    }

    fn apply_palette(&mut self, index: i32) {
        let index = index.clamp(0, PALETTE_COUNT - 1);
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<Theme>().set_palette_index(index);
            ui.global::<SettingsApi>().set_palette(index);
        }
    }

    fn apply_language(&mut self, ru: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ru(ru);
            ui.global::<SettingsApi>().set_ru(ru);
        }
        self.map.borrow_mut().set_language(ru);
        self.achievements.borrow_mut().set_language(ru);
    }

    /// Сохранить текущие настройки: в профиль и в глобальное зеркало.
    fn save_current(&mut self) {
        if self.accounts.borrow().active_profile().is_some() {
            save_settings_file(&profile_settings_path(), self.current);
        }
        save_settings_file(&global_settings_path(), self.current);
        let _ = backup::auto_backup();
        self.refresh_backup_count();
    }

    /// Язык переключили на странице карты/достижений: сохранить без повторной
    /// перерисовки контроллеров.
    pub fn sync_language_from_ui(&mut self, ru: bool) {
        self.current.ru = ru;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsApi>().set_ru(ru);
        }
        save_settings_file(&global_settings_path(), self.current);
        if self.accounts.borrow().active_profile().is_some() {
            save_settings_file(&profile_settings_path(), self.current);
        }
    }

    fn apply_profile_settings(&mut self) {
        self.current = load_settings(&profile_settings_path()).unwrap_or_else(|| {
            load_settings(&global_settings_path()).unwrap_or_default()
        });
        self.apply_all();
        // Зеркалим в глобальные настройки для экрана входа.
        save_settings_file(&global_settings_path(), self.current);
    }

    fn reload_controllers(&mut self) {
        self.map.borrow_mut().reload_account_data();
        self.achievements.borrow_mut().reload_account_data();
    }

    // ── Синхронизация ──────────────────────────────────────────────────────

    fn set_sync_status(&self, text: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsApi>()
                .set_sync_status(SharedString::from(text));
        }
    }

    fn set_sync_busy(&self, busy: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsApi>().set_sync_busy(busy);
        }
    }

    fn update_sync_hint(&self) {
        if self.sync_rx.is_some() {
            return;
        }
        let state = load_sync_state();
        let text = match state.baseline_set() {
            Some(ids) => self.tr(
                &format!("Синхронизировано меток: {}", ids.len()),
                &format!("Synced marks: {}", ids.len()),
            ),
            None => self.tr(
                "Ещё не синхронизировалось с HoYoLAB",
                "Not synced with HoYoLAB yet",
            ),
        };
        self.set_sync_status(&text);
    }

    fn start_sync(&mut self, kind: SyncKind) {
        if self.sync_rx.is_some() {
            return;
        }
        if self.accounts.borrow().active_profile().is_none() {
            let text = self.tr(
                "Сначала войдите в аккаунт HoYoLAB",
                "Sign in to HoYoLAB first",
            );
            self.set_sync_status(&text);
            return;
        }
        let cookie = match self.accounts.borrow().active_cookie() {
            Ok(cookie) => cookie,
            Err(_) => {
                let text = self.tr(
                    "Не удалось расшифровать токен. Добавьте профиль заново.",
                    "Could not decrypt the token. Add the profile again.",
                );
                self.set_sync_status(&text);
                return;
            }
        };
        let lang = if self.ru() { "ru-ru" } else { "en-us" }.to_string();

        let mut changes = Vec::new();
        if kind == SyncKind::Push {
            let local = self.map.borrow().collected_ids();
            let baseline = load_sync_state().baseline_set();
            changes = hoyolab_user::push_changes(&local, baseline.as_ref());
            if changes.is_empty() {
                let text = self.tr(
                    "Нет изменений для отправки",
                    "Nothing to push",
                );
                self.set_sync_status(&text);
                return;
            }
            self.pending_push_local = Some(local);
        }

        let (tx, rx) = crossbeam_channel::bounded(1);
        thread::spawn(move || {
            let result = match kind {
                SyncKind::Pull => hoyolab_user::fetch_marks(&cookie, &lang).map(SyncPayload::Pull),
                SyncKind::Push => hoyolab_user::push_marks(&cookie, &lang, &changes)
                    .map(|_| SyncPayload::Push),
                SyncKind::Refresh => {
                    hoyolab_user::fetch_user_info(&cookie, &lang).map(SyncPayload::User)
                }
            };
            let _ = tx.send(result);
        });

        self.sync_rx = Some(rx);
        self.set_sync_busy(true);
        let text = match kind {
            SyncKind::Pull => self.tr("Подтягиваем метки с HoYoLAB…", "Pulling marks from HoYoLAB…"),
            SyncKind::Push => self.tr("Отправляем изменения на HoYoLAB…", "Pushing changes to HoYoLAB…"),
            SyncKind::Refresh => self.tr("Обновляем профиль…", "Refreshing profile…"),
        };
        self.set_sync_status(&text);
    }

    fn finish_sync(&mut self, result: Result<SyncPayload, ApiError>) {
        self.set_sync_busy(false);
        match result {
            Err(error) => {
                self.pending_push_local = None;
                let text = self.api_error_text(&error);
                self.set_sync_status(&text);
            }
            Ok(payload) => match payload {
                SyncPayload::Pull(marks) => {
                    let remote = hoyolab_user::mark_ids(&marks);
                    let local = self.map.borrow().collected_ids();
                    let baseline = load_sync_state().baseline_set();
                    let merged =
                        hoyolab_user::merge_remote(&local, &remote, baseline.as_ref());
                    self.map
                        .borrow_mut()
                        .set_collected_from_sync(merged.clone());

                    let mut state = load_sync_state();
                    state.set_baseline(&remote);
                    state.last_sync = now_secs();
                    state.last_kind = "pull".to_string();
                    save_sync_state(&state);

                    let text = self.tr(
                        &format!(
                            "Подтянуто с HoYoLAB: {} · локально теперь: {}",
                            remote.len(),
                            merged.len()
                        ),
                        &format!(
                            "Pulled from HoYoLAB: {} · local marks now: {}",
                            remote.len(),
                            merged.len()
                        ),
                    );
                    self.set_sync_status(&text);
                }
                SyncPayload::Push => {
                    if let Some(local) = self.pending_push_local.take() {
                        let mut state = load_sync_state();
                        state.set_baseline(&local);
                        state.last_sync = now_secs();
                        state.last_kind = "push".to_string();
                        save_sync_state(&state);
                    }
                    let text = self.tr(
                        "Изменения отправлены на HoYoLAB",
                        "Changes pushed to HoYoLAB",
                    );
                    self.set_sync_status(&text);
                }
                SyncPayload::User(info) => {
                    if !info.nickname.trim().is_empty() {
                        let _ = self
                            .accounts
                            .borrow_mut()
                            .update_active_name(&info.nickname);
                    }
                    self.refresh_ui();
                    let text = if info.uid.is_empty() {
                        self.tr("Профиль обновлён", "Profile refreshed")
                    } else {
                        self.tr(
                            &format!("Аккаунт: {} (UID {})", info.nickname, info.uid),
                            &format!("Account: {} (UID {})", info.nickname, info.uid),
                        )
                    };
                    self.set_sync_status(&text);
                }
            },
        }
    }

    // ── Вход ───────────────────────────────────────────────────────────────

    fn submit(&mut self) {
        if self.auth_rx.is_some() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let api = ui.global::<AccountApi>();

        let cookie = match api.get_input_mode() {
            0 => hoyolab_user::normalize_cookie(&api.get_cookie_text()),
            _ => hoyolab_user::cookie_from_tokens(
                &api.get_ltoken_text(),
                &api.get_ltuid_text(),
            ),
        };
        let cookie = match cookie {
            Ok(cookie) => cookie,
            Err(error) => {
                let text = if self.ru() {
                    error
                } else {
                    format!("Invalid cookie: {error}")
                };
                api.set_error_text(SharedString::from(text));
                return;
            }
        };

        let lang = if self.ru() { "ru-ru" } else { "en-us" }.to_string();
        let worker_cookie = cookie.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        thread::spawn(move || {
            let _ = tx.send(hoyolab_user::fetch_user_info(&worker_cookie, &lang));
        });

        self.pending_cookie = Some(cookie);
        self.auth_rx = Some(rx);
        api.set_busy(true);
        api.set_error_text(SharedString::new());
    }

    fn finish_auth(&mut self, result: Result<UserInfo, ApiError>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let api = ui.global::<AccountApi>();
        api.set_busy(false);
        match result {
            Err(error) => {
                self.pending_cookie = None;
                let text = self.api_error_text(&error);
                api.set_error_text(SharedString::from(text));
            }
            Ok(info) => {
                let cookie = self.pending_cookie.take().unwrap_or_default();
                let saved = self
                    .accounts
                    .borrow_mut()
                    .upsert_from_user(&info, &cookie);
                match saved {
                    Ok(_) => {
                        api.set_login_open(false);
                        api.set_cookie_text(SharedString::new());
                        api.set_ltoken_text(SharedString::new());
                        api.set_ltuid_text(SharedString::new());
                        api.set_error_text(SharedString::new());
                        api.set_info_text(SharedString::new());
                        self.apply_profile_settings();
                        self.reload_controllers();
                        self.refresh_ui();
                        self.update_sync_hint();
                    }
                    Err(error) => {
                        api.set_error_text(SharedString::from(error));
                    }
                }
            }
        }
    }

    fn api_error_text(&self, error: &ApiError) -> String {
        if error.is_auth() {
            self.tr(
                "Сессия HoYoLAB недействительна. Войдите на act.hoyolab.com и скопируйте cookie заново.",
                "HoYoLAB session is invalid. Sign in at act.hoyolab.com and copy the cookie again.",
            )
        } else {
            match error {
                ApiError::Network(_) => self.tr(
                    "Нет связи с HoYoLAB. Проверьте интернет.",
                    "Cannot reach HoYoLAB. Check your connection.",
                ),
                ApiError::Http(message) => self.tr(
                    &format!("Ошибка HTTP: {message}"),
                    &format!("HTTP error: {message}"),
                ),
                ApiError::Api { retcode, message } => self.tr(
                    &format!("HoYoLAB ответил ошибкой {retcode}: {message}"),
                    &format!("HoYoLAB returned error {retcode}: {message}"),
                ),
                ApiError::Parse(message) => self.tr(
                    &format!("Не удалось разобрать ответ HoYoLAB: {message}"),
                    &format!("Could not parse HoYoLAB response: {message}"),
                ),
                ApiError::Auth { .. } => unreachable!(),
            }
        }
    }

    // ── Профили ────────────────────────────────────────────────────────────

    fn logout(&mut self) {
        self.accounts.borrow_mut().logout();
        if let Some(global) = load_settings(&global_settings_path()) {
            self.current = global;
        }
        self.apply_all();
        self.reload_controllers();
        self.refresh_ui();
        self.set_sync_status("");
    }

    fn activate_profile(&mut self, id: &str) {
        let result = self.accounts.borrow_mut().activate(id);
        match result {
            Ok(()) => {
                self.apply_profile_settings();
                self.reload_controllers();
                self.refresh_ui();
                self.update_sync_hint();
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<AccountApi>().set_login_open(false);
                }
            }
            Err(error) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<AccountApi>()
                        .set_error_text(SharedString::from(error));
                }
            }
        }
    }

    fn open_login(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            let api = ui.global::<AccountApi>();
            api.set_login_open(true);
            api.set_error_text(SharedString::new());
            api.set_info_text(SharedString::new());
        }
    }

    fn cancel_login(&mut self) {
        if self.accounts.borrow().active_profile().is_some() {
            if let Some(ui) = self.ui.upgrade() {
                let api = ui.global::<AccountApi>();
                api.set_login_open(false);
                api.set_error_text(SharedString::new());
                api.set_cookie_text(SharedString::new());
                api.set_ltoken_text(SharedString::new());
                api.set_ltuid_text(SharedString::new());
            }
        }
    }

    // ── Обновление UI ──────────────────────────────────────────────────────

    fn refresh_backup_count(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsApi>()
                .set_auto_backups(backup::count() as i32);
        }
    }

    fn refresh_ui(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let accounts = self.accounts.borrow();
        let active = accounts.active_profile();

        {
            let api = ui.global::<AccountApi>();
            api.set_logged_in(active.is_some());
            api.set_can_cancel(active.is_some());
            api.set_user_name(SharedString::from(
                active.map(|p| p.name.clone()).unwrap_or_default(),
            ));
            api.set_user_uid(SharedString::from(
                active.map(|p| p.uid.clone()).unwrap_or_default(),
            ));
            api.set_user_initial(SharedString::from(
                active.map(|p| p.initial()).unwrap_or_else(|| "?".to_string()),
            ));
            if active.is_none() {
                api.set_login_open(true);
            }

            let entries: Vec<ProfileEntry> = accounts
                .profiles()
                .iter()
                .map(|p| ProfileEntry {
                    id: p.id.clone().into(),
                    name: p.name.clone().into(),
                    uid: p.uid.clone().into(),
                    initial: p.initial().into(),
                    active: accounts.is_active(&p.id),
                })
                .collect();
            api.set_profiles(ModelRc::new(VecModel::from(entries)));
        }

        {
            let api = ui.global::<SettingsApi>();
            api.set_ru(self.current.ru);
            api.set_palette(self.current.theme);
            api.set_data_path(SharedString::from(self.data_path_text()));
            api.set_app_version(SharedString::from(env!("CARGO_PKG_VERSION")));
        }
        self.refresh_backup_count();
    }

    fn data_path_text(&self) -> String {
        let mut text = account::base_dir().display().to_string();
        if self.accounts.borrow().active_profile().is_some() {
            text.push('\n');
            text.push_str(&account::user_data_dir().display().to_string());
        }
        text
    }

    // ── Опрос фоновых задач ───────────────────────────────────────────────

    pub fn poll(&mut self) {
        if let Some(rx) = &self.auth_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.auth_rx = None;
                    self.finish_auth(result);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.auth_rx = None;
                }
            }
        }

        if let Some(rx) = &self.sync_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.sync_rx = None;
                    self.finish_sync(result);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.sync_rx = None;
                    self.set_sync_busy(false);
                }
            }
        }
    }
}

// ── Подписки на UI ─────────────────────────────────────────────────────────

/// Подключить обработчики глоб AccountApi и SettingsApi.
pub fn wire(controller: &Rc<RefCell<SettingsController>>) {
    let Some(ui) = controller.borrow().ui.upgrade() else {
        return;
    };

    {
        let api = ui.global::<AccountApi>();

        let c = controller.clone();
        api.on_submit(move || c.borrow_mut().submit());

        let c = controller.clone();
        api.on_cancel_login(move || c.borrow_mut().cancel_login());

        let c = controller.clone();
        api.on_logout(move || c.borrow_mut().logout());

        let c = controller.clone();
        api.on_open_login(move || c.borrow_mut().open_login());

        let c = controller.clone();
        api.on_activate_profile(move |id| c.borrow_mut().activate_profile(&id));

        let c = controller.clone();
        api.on_set_input_mode(move |mode| {
            if let Some(ui) = c.borrow().ui.upgrade() {
                ui.global::<AccountApi>().set_input_mode(mode);
            }
        });

        let c = controller.clone();
        api.on_paste_cookie(move || {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                if let Ok(text) = clipboard.get_text() {
                    if let Some(ui) = c.borrow().ui.upgrade() {
                        ui.global::<AccountApi>()
                            .set_cookie_text(slint::SharedString::from(text.trim()));
                    }
                }
            }
        });

    }

    {
        let api = ui.global::<SettingsApi>();

        let c = controller.clone();
        api.on_choose_palette(move |index| {
            let index = index.clamp(0, PALETTE_COUNT - 1);
            let mut controller = c.borrow_mut();
            controller.current.theme = index;
            controller.apply_palette(index);
            controller.save_current();
        });

        let c = controller.clone();
        api.on_choose_language(move |ru| {
            let mut controller = c.borrow_mut();
            controller.current.ru = ru;
            controller.apply_language(ru);
            controller.save_current();
        });

        let c = controller.clone();
        api.on_export_backup(move || {
            let controller = c.borrow_mut();
            let path = rfd::FileDialog::new()
                .add_filter("EasyImpact backup", &["json"])
                .set_file_name(format!("easyimpact-backup-{}.json", now_secs()))
                .save_file();
            let Some(path) = path else { return };
            let root = account::base_dir();
            let profiles = account::backup_profiles();
            let status = match backup::export(&root, &profiles, &path) {
                Ok(()) => controller.tr(
                    &format!("Копия сохранена: {}", path.display()),
                    &format!("Backup saved: {}", path.display()),
                ),
                Err(error) => controller.tr(
                    &format!("Не удалось сохранить копию: {error}"),
                    &format!("Could not save backup: {error}"),
                ),
            };
            if let Some(ui) = controller.ui.upgrade() {
                ui.global::<SettingsApi>()
                    .set_backup_status(SharedString::from(status));
            }
            controller.refresh_backup_count();
        });

        let c = controller.clone();
        api.on_import_backup(move || {
            let mut controller = c.borrow_mut();
            let path = rfd::FileDialog::new()
                .add_filter("EasyImpact backup", &["json"])
                .pick_file();
            let Some(path) = path else { return };
            let root = account::base_dir();
            let profiles = account::backup_profiles();
            let status = match backup::import(&root, &profiles, &path) {
                Ok(report) => {
                    controller.apply_profile_settings();
                    controller.reload_controllers();
                    controller.refresh_ui();
                    controller.tr(
                        &format!(
                            "Импортировано профилей: {} · файлов: {} · пропущено профилей: {}",
                            report.profiles, report.files, report.skipped
                        ),
                        &format!(
                            "Imported profiles: {} · files: {} · skipped profiles: {}",
                            report.profiles, report.files, report.skipped
                        ),
                    )
                }
                Err(error) => controller.tr(
                    &format!("Не удалось импортировать копию: {error}"),
                    &format!("Could not import backup: {error}"),
                ),
            };
            if let Some(ui) = controller.ui.upgrade() {
                ui.global::<SettingsApi>()
                    .set_backup_status(SharedString::from(status));
            }
            controller.refresh_backup_count();
        });

        api.on_open_data_dir(move || {
            let path = account::base_dir();
            let _ = fs::create_dir_all(&path);
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("explorer").arg(&path).spawn();
            }
            #[cfg(not(windows))]
            {
                let _ = &path;
            }
        });

        let c = controller.clone();
        api.on_sync_pull(move || c.borrow_mut().start_sync(SyncKind::Pull));

        let c = controller.clone();
        api.on_sync_push(move || c.borrow_mut().start_sync(SyncKind::Push));

        let c = controller.clone();
        api.on_sync_refresh(move || c.borrow_mut().start_sync(SyncKind::Refresh));
    }
}
