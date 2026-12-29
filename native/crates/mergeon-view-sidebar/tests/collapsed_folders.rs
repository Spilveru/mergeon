//! Las carpetas plegadas de Branches y Remotes se recuerdan por repositorio: al
//! cerrar y volver a abrir la aplicación (o al cambiar de pestaña) cada
//! repositorio arranca con sus carpetas como se dejaron.

mod support;

use gpui_kit::TestAppContext;
use mergeon_view_sidebar::SidebarCommand;
use serde_json::{Value, json};
use support::{Harness, TestRepo, default_sections, sections};

/// Lo guardado en `settings.sidebarSections`.
fn saved_sections(h: &Harness, cx: &mut TestAppContext) -> Value {
    h.model.read_with(cx, |model, _| {
        serde_json::to_value(model.backend().storage().get_settings().sidebar_sections)
            .expect("serializable sections")
    })
}

fn saved_folders(h: &Harness, cx: &mut TestAppContext) -> Value {
    saved_sections(h, cx)["collapsedFolders"].clone()
}

/// Cierra la aplicación con `h` abierto y la vuelve a abrir sobre `repo`: otro
/// sidebar, otro modelo y un store que arranca con lo guardado.
async fn restart(h: Harness, repo: &TestRepo, cx: &mut TestAppContext) -> Harness {
    h.settle(cx);
    let sections = saved_sections(&h, cx);
    Harness::open_with(repo, sections, cx).await
}

#[gpui_kit::test]
async fn remembers_collapsed_branch_folders_after_reopening(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    let repo_id = repo.id();
    let h = Harness::open(&repo, cx).await;

    h.click(cx, "branch-folder:feature");
    h.click(cx, "branch-folder:fix");
    h.settle(cx);
    assert_eq!(
        saved_folders(&h, cx),
        json!({ repo_id: { "branch": ["feature", "fix"] } })
    );

    let h = restart(h, &repo, cx).await;
    // Las carpetas siguen plegadas; lo demás, en su sitio.
    assert!(h.exists(cx, "branch-folder:feature"));
    assert!(!h.exists(cx, "branch-folder:feature/auth"));
    assert!(!h.exists(cx, "branch:feature/login"));
    assert!(!h.exists(cx, "branch:feature/auth/oauth"));
    assert!(h.exists(cx, "branch-folder:fix"));
    assert!(!h.exists(cx, "branch:fix/bug"));
    assert!(h.exists(cx, "branch:main"));

    // Desplegarlo todo quita lo que el repositorio tenía guardado.
    h.click(cx, "branch-folder:feature");
    h.click(cx, "branch-folder:fix");
    h.settle(cx);
    assert_eq!(saved_folders(&h, cx), json!({}));
    assert!(h.exists(cx, "branch:feature/login"));
    assert!(h.exists(cx, "branch:fix/bug"));
}

#[gpui_kit::test]
async fn remembers_collapsed_remote_folders_and_remotes_after_reopening(cx: &mut TestAppContext) {
    let repo = TestRepo::new();
    repo.publish_to_origin();
    repo.publish_remote_only_branch("feature/remote-a");
    let repo_id = repo.id();
    let h = Harness::open_with(&repo, sections(&["branches", "remotes"]), cx).await;

    h.click(cx, "remote-branch-folder:origin/feature");
    h.click(cx, "remote:origin");
    h.settle(cx);
    assert_eq!(
        saved_folders(&h, cx),
        json!({
            repo_id: { "remoteBranch": { "origin": ["feature"] }, "remote": ["origin"] }
        })
    );

    let h = restart(h, &repo, cx).await;
    // El remoto sigue plegado entero...
    assert!(h.exists(cx, "remote:origin"));
    assert!(!h.exists(cx, "remote-branch:origin/main"));
    // ...y al desplegarlo, su carpeta `feature` también sigue plegada.
    h.click(cx, "remote:origin");
    assert!(h.exists(cx, "remote-branch:origin/main"));
    assert!(h.exists(cx, "remote-branch-folder:origin/feature"));
    assert!(!h.exists(cx, "remote-branch:origin/feature/remote-a"));
}

#[gpui_kit::test]
async fn keeps_the_collapsed_folders_of_each_repository_apart(cx: &mut TestAppContext) {
    let first = TestRepo::with_nested_branches();
    let second = TestRepo::with_nested_branches();
    let h = Harness::open(&first, cx).await;

    h.click(cx, "branch-folder:feature");
    h.settle(cx);

    // El otro repositorio arranca con todo desplegado...
    h.open_repository(&second, cx).await;
    assert!(h.exists(cx, "branch-folder:feature"));
    assert!(h.exists(cx, "branch:feature/login"));

    // ...y al volver, el primero recuerda lo suyo.
    h.open_repository(&first, cx).await;
    assert!(h.exists(cx, "branch-folder:feature"));
    assert!(!h.exists(cx, "branch:feature/login"));
    assert!(h.exists(cx, "branch-folder:fix"));
}

#[gpui_kit::test]
async fn keeps_the_folder_of_the_current_branch_collapsed_after_reopening(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    let h = Harness::open(&repo, cx).await;

    // HEAD dentro de la carpeta: se puede plegar a mano (muestra el punto
    // activo).
    h.double_click(cx, "branch:feature/auth/oauth");
    h.wait_repo(cx, "the checkout", |repository| {
        repository.current_branch.as_deref() == Some("feature/auth/oauth")
    });
    h.settle(cx);
    h.click(cx, "branch-folder:feature");
    assert!(h.exists(cx, "branch-folder-active:feature"));
    h.settle(cx);

    // Al volver a abrir sigue plegada: el HEAD con el que arranca el
    // repositorio no es un checkout y no la despliega.
    let h = restart(h, &repo, cx).await;
    assert!(h.exists(cx, "branch-folder-active:feature"));
    assert!(!h.exists(cx, "branch-folder:feature/auth"));
    assert!(!h.exists(cx, "branch:feature/auth/oauth"));

    // Un checkout sí la despliega, y eso también se guarda.
    h.run_command(cx, SidebarCommand::CheckoutBranch("feature/login".into()));
    h.wait_repo(cx, "the checkout", |repository| {
        repository.current_branch.as_deref() == Some("feature/login")
    });
    h.settle(cx);
    assert!(h.exists(cx, "branch:feature/login"));
    assert_eq!(saved_folders(&h, cx), json!({}));
}

#[gpui_kit::test]
async fn opens_everything_expanded_when_the_saved_folders_are_malformed(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    let repo_id = repo.id();
    let mut sections = default_sections();
    sections["collapsedFolders"] = json!({ repo_id.clone(): { "branch": 5 } });
    let h = Harness::open_with(&repo, sections, cx).await;

    assert!(h.exists(cx, "branch:feature/login"));
    assert!(h.exists(cx, "branch-folder:feature/auth"));
    assert!(h.exists(cx, "branch:fix/bug"));

    // A partir de ahí, guardar deja la entrada como debe ser.
    h.click(cx, "branch-folder:fix");
    h.settle(cx);
    assert_eq!(
        saved_folders(&h, cx),
        json!({ repo_id: { "branch": ["fix"] } })
    );
}

#[gpui_kit::test]
async fn collapsing_before_the_settings_load_keeps_what_was_saved(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    let saved = json!({
        repo.id(): { "branch": ["feature"] },
        "/work/other": { "branch": ["topic"] }
    });
    let mut sections = default_sections();
    sections["collapsedFolders"] = saved.clone();

    let h = Harness::mount_on_open_repository(
        &repo,
        sections,
        |sidebar, cx| sidebar.toggle_branch_folder("fix", cx),
        cx,
    )
    .await;
    h.settle(cx);

    assert_eq!(saved_folders(&h, cx), saved);
}

#[gpui_kit::test]
async fn saving_forgets_the_folders_and_remotes_that_no_longer_exist(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    repo.publish_to_origin();
    repo.publish_remote_only_branch("feature/remote-a");
    let repo_id = repo.id();
    let mut sections = sections(&["branches", "remotes"]);
    sections["collapsedFolders"] = json!({
        repo_id.clone(): {
            "branch": ["feature/auth", "gone"],
            "remoteBranch": { "origin": ["feature", "gone"], "removed": ["feature"] },
            "remote": ["origin", "removed"]
        },
        "/work/other": { "branch": ["topic"] }
    });
    let h = Harness::open_with(&repo, sections, cx).await;

    h.click(cx, "branch-folder:fix");
    h.settle(cx);

    assert_eq!(
        saved_folders(&h, cx),
        json!({
            repo_id: {
                "branch": ["feature/auth", "fix"],
                "remoteBranch": { "origin": ["feature"] },
                "remote": ["origin"]
            },
            "/work/other": { "branch": ["topic"] }
        })
    );
}

#[gpui_kit::test]
async fn a_checkout_from_a_detached_head_unfolds_the_folder(cx: &mut TestAppContext) {
    let repo = TestRepo::with_nested_branches();
    repo.git(&["checkout", "--detach", "HEAD"]);
    let h = Harness::open(&repo, cx).await;
    assert!(h.exists(cx, "detached-head"));

    h.click(cx, "branch-folder:feature");
    h.settle(cx);
    assert!(!h.exists(cx, "branch:feature/login"));

    h.run_command(cx, SidebarCommand::CheckoutBranch("feature/login".into()));
    h.wait_repo(cx, "the checkout", |repository| {
        repository.current_branch.as_deref() == Some("feature/login")
    });
    h.settle(cx);
    assert!(h.exists(cx, "branch:feature/login"));
    assert_eq!(saved_folders(&h, cx), json!({}));
}
