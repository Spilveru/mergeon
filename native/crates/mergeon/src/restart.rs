//! Salir y relanzar la app después de instalar una actualización.

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::{App, Entity};
use mergeon_app::AppModel;
use mergeon_updater::{AppUpdater, AppUpdaterBuilder, QuitRequest};

pub(crate) type QuitRequests = mpsc::UnboundedReceiver<QuitRequest>;

/// El actualizador pide la salida desde un hilo propio: el canal la lleva al de la interfaz.
pub(crate) fn build_updater(builder: AppUpdaterBuilder) -> (AppUpdater, QuitRequests) {
    let (sender, requests) = mpsc::unbounded();
    let updater = builder
        .on_quit(move |request| {
            if sender.unbounded_send(request.clone()).is_err() {
                log::debug!("[updater] the app is already restarting");
            }
        })
        .build();
    (updater, requests)
}

pub(crate) fn restart_on_request(
    mut requests: QuitRequests,
    model: &Entity<AppModel>,
    cx: &mut App,
) {
    let model = model.clone();
    cx.spawn(async move |cx| {
        let Some(request) = requests.next().await else {
            return;
        };
        // Sin esto, varios clics abrirían varias copias.
        drop(requests);

        // La copia nueva lee los ajustes al arrancar: antes hay que guardarlos.
        let shutdown = model.update(cx, |model, cx| model.shutdown(cx));
        shutdown.await;

        if let Some(relaunch) = request.relaunch
            && let Err(error) = relaunch.spawn()
        {
            log::error!("[updater] could not relaunch the app: {error}");
        }
        cx.update(|cx| cx.quit());
    })
    .detach();
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui_kit::TestAppContext;
    use mergeon_app::AppUpdaterBridge;
    use mergeon_app::testing::TestBackend;
    use mergeon_updater::testing::{FakeTransport, RecordingInstaller};
    use mergeon_updater::{
        Arch, CheckOptions, Env, InstallOutcome, Platform, RelaunchCommand, UpdateStatus,
        UpdaterConfig, generate_signing_keypair, sha512_base64,
    };

    use super::*;

    const PATIENCE: Duration = Duration::from_secs(20);
    const APPIMAGE: &str = "Mergeon-0.2.0.AppImage";

    fn downloaded_update(cache: &Path, relaunch: RelaunchCommand) -> (AppUpdater, QuitRequests) {
        let (private_key, public_key) = generate_signing_keypair().unwrap();
        let data = b"appimage".to_vec();
        let hash = sha512_base64(&data);
        let transport = FakeTransport::new().with_signing_key(private_key);
        transport.serve(
            "latest-linux.yml",
            format!(
                "version: 0.2.0\nfiles:\n  - url: {APPIMAGE}\n    sha512: {hash}\n    size: {}\npath: {APPIMAGE}\nsha512: {hash}\n",
                data.len()
            ),
        );
        transport.serve_file(APPIMAGE, data);

        let env = Env::from_pairs([
            ("APP_UPDATE_FEED_URL", "https://updates.example.com/app"),
            ("APPIMAGE", "/opt/Mergeon.AppImage"),
        ]);
        let mut config = UpdaterConfig::from_env(
            Some("0.1.0".to_string()),
            true,
            Platform::Linux,
            Arch::X64,
            &env,
            cache,
        );
        config.public_key = Some(public_key);

        let (updater, requests) = build_updater(
            AppUpdater::builder(config)
                .transport(Arc::new(transport))
                .installer(Arc::new(RecordingInstaller::with_outcome(InstallOutcome {
                    relaunch: Some(relaunch),
                }))),
        );
        updater.check(CheckOptions::manual());
        assert!(updater.wait_idle(PATIENCE));
        assert_eq!(updater.state().status, UpdateStatus::Downloaded);
        (updater, requests)
    }

    #[gpui_kit::test]
    async fn installing_an_update_relaunches_the_app_once(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let launches = dir.path().join("launches");
        let (updater, requests) = downloaded_update(
            dir.path(),
            RelaunchCommand {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".to_string(),
                    "echo launched >> \"$LAUNCHES\"".to_string(),
                ],
                env: vec![("LAUNCHES".to_string(), launches.display().to_string())],
            },
        );
        let bridge = Arc::new(AppUpdaterBridge::new(Arc::new(updater)));
        let (backend, events) = TestBackend::new().with_updater(bridge).build();
        // Sin ventana, como en macOS después de cerrarla.
        let model = cx.update(|cx| {
            let model = AppModel::init(backend, events, cx);
            restart_on_request(requests, &model, cx);
            model
        });

        let clicks = model.update(cx, |model, cx| {
            [model.install_update(cx), model.install_update(cx)]
        });
        for click in clicks {
            click.await;
        }

        let deadline = Instant::now() + PATIENCE;
        while !launches.exists() {
            assert!(Instant::now() < deadline, "the app was not relaunched");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(std::fs::read_to_string(&launches).unwrap(), "launched\n");
    }
}
