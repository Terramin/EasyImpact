slint::include_modules!();

mod account;
mod achievements;
mod backup;
mod cache;
mod capture;
mod hoyolab;
mod hoyolab_user;
mod icons;
mod lru;
mod map_controller;
mod settings;
mod tiles;
mod vision;

use std::{cell::RefCell, rc::Rc, time::Duration};

use achievements::AchievementsController;
use map_controller::MapController;
use settings::{wire, SettingsController};
use slint::ComponentHandle;

fn main() -> anyhow::Result<()> {
    // Профили загружаются до контроллеров: они выбирают каталог данных.
    let accounts = Rc::new(RefCell::new(account::AccountManager::load()));

    let ui = AppWindow::new()?;
    let map = Rc::new(RefCell::new(MapController::new(ui.as_weak())));
    let achievements = Rc::new(RefCell::new(AchievementsController::new(ui.as_weak())));
    let settings = Rc::new(RefCell::new(SettingsController::new(
        ui.as_weak(),
        accounts.clone(),
        map.clone(),
        achievements.clone(),
    )));
    settings.borrow_mut().init();

    {
        let api = ui.global::<MapApi>();

        let c = map.clone();
        api.on_pan(move |dx, dy| c.borrow_mut().pan(dx as f64, dy as f64));

        let c = map.clone();
        api.on_zoom_at(move |delta, fx, fy| {
            c.borrow_mut().zoom_at(delta as f64, fx as f64, fy as f64)
        });

        let c = map.clone();
        api.on_zoom_by(move |delta| c.borrow_mut().zoom_by(delta as f64));

        let c = map.clone();
        api.on_reset_view(move || c.borrow_mut().reset_view());

        let c = map.clone();
        api.on_search_changed(move |text| c.borrow_mut().search(text.to_string()));

        let c = map.clone();
        api.on_paste_search(move || c.borrow_mut().paste_search());

        let c = map.clone();
        let s = settings.clone();
        let w = ui.as_weak();
        api.on_toggle_language(move || {
            c.borrow_mut().toggle_language();
            if let Some(ui) = w.upgrade() {
                s.borrow_mut().sync_language_from_ui(ui.get_ru());
            }
        });

        let c = map.clone();
        api.on_select_group(move |id| c.borrow_mut().select_group(id));

        let c = map.clone();
        api.on_toggle_group_enabled(move |id| c.borrow_mut().toggle_group_enabled(id));

        let c = map.clone();
        api.on_toggle_type(move |id| c.borrow_mut().toggle_type(id));

        let c = map.clone();
        api.on_reset_filters(move || c.borrow_mut().reset_filters());

        let c = map.clone();
        api.on_marker_clicked(move |id| c.borrow_mut().marker_clicked(id));

        let c = map.clone();
        api.on_map_clicked(move || c.borrow_mut().close_popup());

        let c = map.clone();
        api.on_close_popup(move || c.borrow_mut().close_popup());

        let c = map.clone();
        api.on_toggle_collected(move |id| c.borrow_mut().toggle_collected(id));

        let c = map.clone();
        api.on_center_marker(move |id| c.borrow_mut().center_marker(id));

        let c = map.clone();
        api.on_toggle_offline_download(move || c.borrow_mut().toggle_offline_download());

        let c = map.clone();
        api.on_toggle_hide_collected(move || c.borrow_mut().toggle_hide_collected());
    }

    {
        let api = ui.global::<AchievementsApi>();

        let c = achievements.clone();
        api.on_select_category(move |id| c.borrow_mut().select_category(id));

        let c = achievements.clone();
        api.on_toggle_done(move |id| c.borrow_mut().toggle_done(id));

        let c = achievements.clone();
        api.on_search_changed(move |text| c.borrow_mut().search(text.to_string()));

        let c = achievements.clone();
        api.on_paste_search(move || c.borrow_mut().paste_search());

        let c = achievements.clone();
        api.on_cv_stop(move || c.borrow_mut().stop_cv());

        let c = achievements.clone();
        api.on_start_capture(move |kind| c.borrow_mut().start_capture(kind));

        let c = achievements.clone();
        api.on_set_filter(move |mode| c.borrow_mut().set_filter(mode));

        let c = achievements.clone();
        api.on_toggle_cv_panel(move || c.borrow_mut().toggle_cv_panel());

        let c = achievements.clone();
        let s = settings.clone();
        let w = ui.as_weak();
        api.on_toggle_language(move || {
            c.borrow_mut().toggle_language();
            if let Some(ui) = w.upgrade() {
                s.borrow_mut().sync_language_from_ui(ui.get_ru());
            }
        });

        let c = achievements.clone();
        api.on_scan_folder(move || c.borrow_mut().scan_folder());

        let c = achievements.clone();
        api.on_open_detail(move |id| c.borrow_mut().open_detail(id));

        let c = achievements.clone();
        api.on_close_detail(move || c.borrow_mut().close_detail());

        let c = achievements.clone();
        api.on_toggle_stage(move |id| c.borrow_mut().toggle_stage(id));
    }

    // Периодически забираем результаты фоновых задач.
    let timer = slint::Timer::default();
    {
        let map = map.clone();
        let achievements = achievements.clone();
        let settings = settings.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                map.borrow_mut().poll();
                achievements.borrow_mut().poll();
                settings.borrow_mut().poll();
            },
        );
    }

    wire(&settings);

    map.borrow_mut().start();

    ui.run()?;
    drop(timer);
    Ok(())
}
