# Convenciones de la interfaz

Convenciones de los crates de interfaz. Las pantallas vienen de la app Electron
(Vue), ya retirada y ausente de este repositorio; la estética actual es «Señal».
Los componentes `.vue` que nombran los documentos `view-*.md` son los originales
de cada pieza (ver [`backend-port.md`](backend-port.md)).

Stack: [GPUI Kit](https://gpui-kit.com) 0.7 (`gpui-kit`, que reexporta GPUI y
`gpui_kit::component`). Nunca inventar una API: buscar la firma real en el fuente
del crate (`~/.cargo/registry/src/`).

## Crates

| Crate | Contenido |
|---|---|
| `mergeon-ui` | Sistema de diseño: tema, paleta, íconos, componentes compartidos. Sin lógica de app. |
| `mergeon-app` | Capa de aplicación: `AppModel` (estado global), servicios de backend, acciones. Sin render. |
| `mergeon-view-*` | Una familia de pantallas por crate. Dependen de `mergeon-ui`, `mergeon-app`, `mergeon-model`. |
| `mergeon` | Binario: ventana, cáscara (rail, pestañas, toolbar) y composición de las vistas. |

## Compilar y ver

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd native
cargo check -p <crate>                 # usa native/target, compartido (GPUI ya está compilado ahí)
cargo clippy -p <crate> --all-targets -- -D warnings
cargo fmt -p <crate>
cargo test -p <crate>
```

- Para ver una ventana sin usar la pantalla:
  `native/tools/shot.sh <salida.png> [segundos] [-- args]` lanza
  `native/target/debug/mergeon` (o el binario de `MERGEON_BIN`) en un display
  virtual y guarda una captura; `native/tools/in-x.sh <comando>` corre cualquier
  comando en ese display. Las capturas van en `native/target-shots/`.

## Estética

- **Componentes: usar siempre los de `mergeon_ui`** (`button`, `input`, `textarea`,
  `checkbox`, `radio_group`, `select`, `tabs`, `badge`, `status_badge`, `alert`,
  `kbd`, `spinner`, `empty_state`, `icon`, `hover_card`, `tooltip`, y los módulos
  `dialog`, `toast`, `menu`, `style`). Catálogo con ejemplos en
  `native/docs/ui-components.md`; galería viva en
  `crates/mergeon-ui/examples/gallery.rs`. Los componentes equivalentes de
  gpui-kit (su `Button`, `Dialog`, `Notification`...) tienen otras medidas: no usarlos
  directamente salvo los que `mergeon_ui` no cubre (`resizable`, `Scrollbar`,
  `v_virtual_list`, `Tree`, `TitleBar`...).
- El rem de la ventana es 16px, así que las utilidades de GPUI miden lo mismo que
  las de Tailwind (`h_8()` = 32px, `text_sm()` = 14px). El texto base de 13px
  (Señal) lo fija `mergeon_ui::init`.
- La app arranca con `.with_assets(mergeon_ui::Assets)` y `mergeon_ui::init(cx)`.
- GPUI no tiene `backdrop-filter`: en vez de desenfocar el fondo se usa un color
  opaco.
- Tema: `mergeon_ui::init(cx)` registra las fuentes (Geist y Geist Mono) y el
  tema «Señal» claro/oscuro que genera `native/tools/gen-theme.py` (fuente de
  verdad: los tokens de Señal).
- Colores **siempre** del tema: `cx.theme().<token>` (gpui-kit) o
  `cx.palette().<token>` (`mergeon_ui::ActivePaletteExt`: `card`, `sidebar_*`,
  `primary_soft`, `success_soft`, `floating_border`...). Nada de colores literales
  salvo excepciones como los carriles del grafo.
- Íconos con otro nombre que en versiones anteriores de Lucide:
  `History` → `Lucide::RotateCcwClock`, `FileCode2` → `Lucide::FileCodeCorner`. Si
  falta otro, buscar su nombre actual en el enum `Lucide`.
- Íconos: catálogo Lucide completo, `Icon::new(mergeon_ui::Lucide::GitBranch)`.
- Medidas: las utilidades de GPUI siguen la escala de Tailwind (`.h_8()`,
  `.gap_2()`, `.text_sm()`; 1 unidad = 4px), con los radios `Radius` de Señal
  (0–6px). Base de texto 13px.
- Texto de interfaz en inglés.

## Convenciones de código

- Identificadores en inglés, comentarios en español solo donde expliquen un porqué.
- Vistas con estado: `struct` + `impl Render`, creadas con `cx.new`. Piezas sin
  estado: `#[derive(IntoElement)]` + `impl RenderOnce`.
- El estado de la app vive en `mergeon-app` (`AppModel`). Las vistas lo
  observan (`cx.observe`) y llaman a sus métodos; no guardan copias de datos del
  repo salvo estado puramente visual (selección, scroll, pestaña activa).
- Git y disco **nunca** en el hilo de UI: `cx.background_spawn` / los métodos
  async de `mergeon-app`.
- IDs de elementos derivados del dominio (hash, ruta, nombre de rama), no índices.
- Listas largas virtualizadas (`uniform_list`, `v_virtual_list`).
- Sin `unwrap()` sobre datos externos.
- Tests: `#[gpui_kit::test]` para interacción.

## Crates de vistas (`mergeon-view-*`)

- **Datos y acciones** siempre vía `mergeon_app::AppModel` (ver
  [`app-api.md`](app-api.md) y [`app-layer.md`](app-layer.md)).
- **Límites entre vistas**: una vista no usa otra directamente. Emite un evento
  propio (`impl EventEmitter<...>`) o usa uno de `AppModel`, y la cáscara
  (`crates/mergeon`) lo conecta.
- **API del crate**: `pub fn init(cx: &mut App)` (acciones/atajos propios, si los
  hay) y una o más vistas (`Entity`) con constructor `new(..., window, cx)`.
  Diálogos como funciones `open_*(…, window, cx)` sobre `mergeon_ui::dialog`.
- **Galería**: `examples/<vista>_gallery.rs` — una ventana que arranca un
  `AppModel` real sobre el repo de demostración (`native/tools/make-fixture.sh`,
  en un directorio temporal) y muestra la vista sola, con variables de entorno
  para elegir tema (`MERGEON_THEME`) y estado (qué sección, qué diálogo abierto,
  qué menú). Capturar con `MERGEON_BIN=native/target/debug/examples/<…>
  native/tools/shot.sh native/target-shots/<vista>-<caso>-<tema>.png 5`.
- **Documentación**: `native/docs/view-<nombre>.md` con la API pública y los
  eventos que emite.
