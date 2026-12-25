# Capa de aplicación

Entre el backend (crates sin UI) y las vistas (GPUI) hay dos capas. Conservan la
división y los nombres de la app Electron de la que viene Mergeon: donde había un
canal IPC, un store o un composable, hay un método con el mismo nombre en
snake_case. Aquella versión ya no existe ni está en este repositorio (ver
[`backend-port.md`](backend-port.md)).

```
vistas (mergeon-view-*, mergeon)
        │  observan y llaman
        ▼
mergeon-app      AppModel (Entity de GPUI): estado global + flujos async
        │
        ▼
mergeon-backend  Backend: un método síncrono por operación, sin GPUI
        │
        ▼
mergeon-git-ops · mergeon-git-query · mergeon-runtime · mergeon-store · mergeon-github · mergeon-updater · mergeon-gitcmd
```

## `mergeon-backend` (sin GPUI)

Un `Backend` (`Send + Sync`, se comparte con `Arc`) con un método por operación,
agrupados por área. `channels.rs` relaciona cada uno con el canal IPC del que
viene:

- `backend.git()` — los canales `git:*`. Las lecturas delegan en
  `mergeon-git-query` y devuelven `Result`. Las mutaciones pasan por la cola de
  `mergeon-runtime`, que fija su `operation`, su clave de dedupe, su timeout
  (local o de red) y si se pueden cancelar, y devuelven siempre un resultado
  estructurado, nunca `Err`. Aquí viven también las que mezclan lógica propia con
  una operación (`clone`, `init_repository`, `add_to_ignore`, `setup_tracking`...).
- `backend.storage()` — `mergeon_store::Store`.
- `backend.github()` — `mergeon_github::GitHubClient`.
- `backend.shell()` — abrir URL, abrir ruta, mostrar en el explorador, abrir terminal; nativo por plataforma.
- `backend.updater()` — `mergeon_updater::AppUpdater`.
- Eventos hacia arriba (`git:status-changed`, `git:operation-event`,
  `updater:event`): un único `BackendEvent` entregado por un callback
  `Fn(BackendEvent) + Send + Sync` que se fija al construir. La capa de arriba lo
  reenvía al hilo de UI.

Todo es síncrono y bloqueante; lo llama `mergeon-app` desde hilos de fondo.
`dialog:openDirectory` y `app:*` (minimizar, salir, recargar, tema de la barra de
título) no van aquí: son de la ventana y los resuelve la capa GPUI.

## `mergeon-app` (GPUI, sin render)

- `AppModel`: una `Entity` de GPUI con el estado global (repositorios, GitHub,
  registro de operaciones, actualizador) y los ajustes.
  `AppModel::init(backend, cx)` la crea y la registra; `AppModel::global(cx)`
  devuelve el `Entity<AppModel>`. Las vistas la observan con `cx.observe` y leen
  con `model.read(cx)`.
- Los repositorios abiertos son `mergeon_model::Repository` (las transformaciones
  puras ya están ahí). `AppModel` añade lo que persiste o llama al backend.
- Cada acción es un método de `AppModel` (o de un sub-objeto suyo). Los que hacen
  trabajo async devuelven `Task<T>`: lanzan el backend con `cx.background_spawn`,
  y al volver aplican el resultado al modelo y hacen `cx.notify()`.
- La interfaz global se pide a través de un trait inyectado, `UiHost`:
  notificaciones (`notify.success/error/warning/info` con sus opciones),
  `confirm`, `prompt` y el selector de directorio. La cáscara instala la
  implementación real; los tests usan una que registra lo pedido y responde lo
  que el test indique. Así los flujos quedan lineales con `await`.
- Lo que una vista necesita saber además de "algo cambió" se emite como evento
  (`cx.emit(AppEvent::...)`, `AppModel: EventEmitter<AppEvent>`): mutación
  registrada en un repo (para recargar historial), petición de abrir Settings en
  una sección, petición de foco en la búsqueda de commits, etc.
- Los eventos del backend llegan por un canal y se aplican en el hilo de UI
  (estado → modelo, operación → log y cola, updater → estado del updater).
- Estado puramente visual (qué diálogo está abierto, selección, scroll) no va
  aquí: es de cada vista.

Tests: `#[gpui_kit::test]` con repos git reales en temporales y un `UiHost` de
prueba.
