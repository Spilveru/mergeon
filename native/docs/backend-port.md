# Convenciones del backend

Convenciones de los crates sin interfaz. Vienen del port de Mergeon de Electron
a Rust, ya terminado: el backend conserva los comandos de git, los mensajes y
las formas de datos de la versión anterior, y varias reglas se entienden por eso.

La app Electron se retiró en noviembre de 2026 y su código no está en este
repositorio (el historial empieza en la 0.14.0). Los archivos `.js` y `.vue` que
nombran estos documentos y algunos comentarios del código son de esa versión:
dicen de dónde viene cada pieza, no dónde buscarla.

## Crates

| Crate | Contenido | Origen |
|---|---|---|
| `mergeon-gitcmd` | Ejecutor de `git`, contexto de operación, estado estructurado. | `git-operations.js`, `git-operation-context.js` |
| `mergeon-git-ops` | Operaciones que mutan el repo. | `git-operations.js` |
| `mergeon-git-query` | Lecturas. | `git-handlers.js` y servicios pequeños |
| `mergeon-runtime` | Cola de mutaciones y watcher. | `repository-mutation-gate.js`, `repository-status-watch.js` |
| `mergeon-store` | Configuración persistente. | `store.js`, `storage-handlers.js` |
| `mergeon-github` | Cliente GitHub. | `github-auth-client.js`, `github-repo-url.js`, `github-handlers.js` |
| `mergeon-model` | Lógica pura de la interfaz: funciones sin estado y sin GPUI. | `src/lib`, `src/utils` y parte de los stores |

## Convenciones

- **API síncrona y bloqueante.** Nada de async ni runtimes. La UI llama desde un
  hilo de fondo. La concurrencia interna se hace con `std::thread`.
- **Formas de datos.** Structs con `serde::{Serialize, Deserialize}` y campos en
  camelCase (`#[serde(rename_all = "camelCase")]`; los pocos en snake_case, como
  `not_added`, se renombran a mano). Lo que puede faltar es `Option<_>`. Los
  valores de `code`, `outcome` y `operation` son parte del contrato: los leen la
  interfaz y el registro de operaciones. Los enums de strings
  (`outcome`, `code`...) son enums de Rust con `as_str()`.
- **Contrato de errores (dual, intencional):**
  - Lecturas: `Result<T, E>`; el mensaje del error es `"<prefijo>: <mensaje>"`.
  - Mutaciones: devuelven **siempre** el objeto de resultado estructurado
    (`success`, `operation`, `outcome`, `code`, `message`, ...), nunca `Err`.
- **Sin pánicos en código de librería**: nada de `unwrap()`/`expect()` salvo
  invariantes internos evidentes (locks, regex constantes).
- **Identificadores en inglés, comentarios en español**, como el resto del código.
  Comentarios solo donde aporten un porqué.
- **Multiplataforma.** Debe compilar y funcionar en Linux, Windows y macOS. Rutas
  con `Path`/`PathBuf`; lo específico de una plataforma detrás de `cfg`.

## Ejecutar git

`mergeon_gitcmd::Git` conserva la semántica de simple-git, la biblioteca que
usaba la app Electron:

- `Git::raw` falla solo si git sale ≠ 0 **y** escribió en stderr; el mensaje del
  error es `stdout + stderr` sin recortar. Salida ≠ 0 con stderr vacío se
  resuelve con stdout. Para decidir por código de salida usar `Git::exec`, que
  devuelve stdout, stderr y código.
- `Git::revparse` devuelve la salida recortada; `Git::status`, el estado ya
  interpretado.
- La configuración y el entorno de una llamada van en
  `Git::new(path).with_config([...])` y `Git::with_env`.
- No hay métodos de alto nivel (`merge`, `pull`, `commit`...): se ejecuta el
  comando y se interpreta solo lo que se usa del resultado.
- **Las rutas son literales.** Git lee `[id].tsx` o `*` como patrones: las
  escrituras usan `git_for_paths` (`mergeon-git-ops`) y las lecturas
  `literal_pathspec` (`mergeon-git-query`), nunca los dos a la vez.
- El contexto de operación (`mergeon_gitcmd::run_with_operation_context` /
  `current_operation_context`) es un thread-local, así que un `Git` hay que
  crearlo en el hilo que ejecuta la operación. `operation_control_code` dice si
  un error fue una cancelación o un tiempo agotado.

## Tests

- Con un repositorio git real en un directorio temporal (`tempfile`) y un origin
  bare local cuando haga falta un remoto. Dobles de prueba, solo cuando el caso
  no se pueda provocar con git real.
- Los repos de prueba fijan identidad (`user.name`, `user.email`),
  `commit.gpgsign=false` y rama inicial `main`, sin depender de la configuración
  global de la máquina.
- Los tests deben pasar en paralelo (`cargo test` usa varios hilos) y sin red.
