# Terminal integrado con estado del agente

Plan y decisiones del terminal de Mergeon: un panel inferior por repositorio
con shells y agentes (Claude Code, Codex), y un indicador por sesión que dice si
el agente **trabaja**, **te necesita** o **terminó**, visible también en la
pestaña del repo, en los worktrees del Live Canvas y por Remote Watch.

## Decisiones vigentes (2026-12-19)

| Tema | Decisión |
|---|---|
| Ubicación | **Panel inferior** por repositorio, con su tira de pestañas; `Ctrl+`` lo muestra u oculta. No es una cuarta pestaña fija. |
| Plataformas | **Linux, macOS y Windows desde la fase 1.** El canal de estado no usa scripts de shell (helper en Rust), así que funciona igual en los tres. |
| Hooks de Claude Code | Por defecto, **`claude --settings <archivo>`** por sesión, sin tocar la configuración del usuario. Opcional, con botón explícito: **instalar hooks globales** en `~/.claude/settings.json` (respaldo previo, entradas marcadas, idempotente, con desinstalación). Los hooks globales no hacen nada fuera de Mergeon. |
| Emulación VT | `alacritty_terminal` 0.26 (crates.io, Apache-2.0): PTY en Unix y ConPTY en Windows. |
| Render | `Element` propio de GPUI. Se pueden portar `terminal_element.rs` y `mappings/keys.rs` de Zed (GPL-3.0-or-later, compatible) con cabecera de atribución y entrada en `THIRD-PARTY-NOTICES.md`. Los crates de Zed no se usan tal cual: dependen de `workspace`/`project` y de gpui por git. |
| Lectura de la PTY | Hilo lector propio (no el `EventLoop` de alacritty): permite interceptar OSC 9/777/133 antes de alacritty y pintar a lo sumo una vez por frame. |
| Remote Watch | Sigue siendo **solo lectura**: por la red viaja el *estado* del agente, nunca input ni salida de un terminal. |

Fuera de alcance: sesiones que sobrevivan al cierre (no es tmux), leer
transcripts del agente, exponer una PTY por la red.

## Estado de la fase 0 (spike, 2026-12-19)

Hecho en la rama `feat/terminal-panel`:

- **`mergeon-terminal`** (sin GPUI): `Terminal::spawn` (PTY + `Term`), escritura,
  pegado con bracketed paste, resize, scroll, `snapshot()` en tramos por estilo
  (caracteres anchos en su propio tramo de dos celdas), `keys::key_to_bytes`
  (xterm, DECCKM, modificadores) y `osc::OscScanner` (OSC 9/777/133). 20 tests,
  incluidos PTY real: salida, código de salida, teclado, resize visto por
  `stty size`, OSC 9 y estilos.
- **Hilo lector:** `pty_loop.rs` es el `EventLoop` de alacritty 0.26 adaptado
  (Apache-2.0, atribución en la cabecera y en `THIRD-PARTY-NOTICES.md`) con un
  `tap` que ve los bytes antes del parser. Decisión cerrada: así se mantiene el
  manejo de PTY/ConPTY de alacritty en los tres sistemas y se interceptan las
  OSC que alacritty ignora.
- **`mergeon-view-terminal`**: `TerminalView` + `TerminalElement` (fondos, texto
  con ancho forzado por celda, cursor bloque/barra/subrayado/hueco, negrita,
  cursiva, subrayados, tachado, DIM) y paleta ANSI clara/oscura. Galería
  `examples/terminal_gallery.rs`.
- **Verificado en Linux (Xvfb + xdotool):** colores ANSI/256/truecolor, `git log
  --graph --color`, `vi`, `top`, la interfaz de `claude`, texto escrito por
  teclado, CJK a dos celdas, temas claro y oscuro.
- **Windows y macOS:** `mergeon-terminal` compila para `x86_64-pc-windows-msvc`
  y `aarch64-apple-darwin` (`cargo check`). La vista GPUI solo se puede
  comprobar en el CI de cada sistema (shaders nativos).

Lo pendiente que dejó la fase 0 se cerró en la fase 1 (abajo).

## Estado de la fase 1 (terminal MVP, 2026-12-19)

- **Panel inferior** (`TerminalPanel`): pestañas (título por OSC 0/2), `+`,
  cerrar (clic central también), ocultar, redimensionar arrastrando el borde
  superior (120 px – 70 % de la ventana). Va al pie de la columna derecha de
  `RepositoryWorkspaceView`, con el shell en la carpeta del repositorio.
  Ocultarlo no mata los shells; cuando un shell termina su pestaña se cierra, y
  sin pestañas el panel se oculta.
- **Estado por repositorio:** `RepositoryWorkspace.terminalOpen` y
  `terminalHeight` (sesión, camelCase, normalizados). Al restaurar la sesión el
  panel vuelve abierto, con un shell nuevo y sin robar el foco.
- **Atajo `ctrl+`` `** (`ShortcutAction::ToggleTerminal`, personalizable, también
  en macOS como en VS Code), menú View → Terminal y paleta ("Toggle terminal
  panel").
- **Teclas frente a la app.** GPUI despacha los atajos antes que el teclado de la
  vista, así que `shortcuts::bind_keys` reasigna en el contexto `Terminal` los
  combos de la app que son del terminal a `SendKeystroke`: Ctrl+letra y Ctrl+`/
  \ [ ] - _ @` sin Shift (Ctrl+W, Ctrl+R, Ctrl+Z…) y Alt+letra/flecha. Siguen
  siendo de la app los que llevan Cmd/Super o Shift, Ctrl+Tab, Ctrl+número,
  Ctrl+`` ` ``, Alt+número y Ctrl+Alt. Además el terminal cuenta como campo de
  texto para las guardas de `run_now`: ahí solo valen los atajos `in_editable`.
- **Texto e IME.** La vista implementa `EntityInputHandler`: el texto llega por la
  vía de entrada de la plataforma (IME, teclas muertas, AltGr; en macOS Option
  compone) y el texto en composición se pinta subrayado sobre el cursor. El
  teclado solo codifica lo que no es texto (`keys::is_text_input`).
- **Copiar y pegar.** Ctrl+Shift+C/V (Cmd+C/V en macOS), Shift+Insert, pegado con
  bracketed paste. En Linux la selección va a la selección primaria y el clic
  central la pega.
- **Ratón.** Selección arrastrando (también fuera del panel), doble clic palabra,
  triple clic línea, Shift+clic extiende; Ctrl/Cmd+clic abre links (OSC 8 o URL
  `http(s)://`/`file://` en la línea lógica); mouse reporting SGR/X10 (clic,
  arrastre, rueda) cuando el programa lo pide, con Shift para forzar la
  selección.
- **Entorno.** Las variables se quitan de verdad: en Unix el shell va detrás de
  `/usr/bin/env -u …`. El panel quita las del AppImage (`APPIMAGE`, `APPDIR`,
  `OWD`, `ARGV0`, `APP_UPDATE_FEED_URL`) y `GIT_DIR`/`GIT_WORK_TREE`/
  `GIT_INDEX_FILE`.
- **Cerrar con un proceso vivo** pide confirmación (Unix: `tcgetpgrp` del master
  frente al pid del shell). En Windows aún no se detecta (`None`): cierra sin
  preguntar.
- **OSC 52** queda desactivado por defecto (`osc52_copy: false`).
- **Verificado en Linux (Xvfb + xdotool, app completa):** abrir/ocultar/restaurar,
  pestañas, colores, Ctrl+R de bash (en la app es recargar), copiar/pegar,
  selección, confirmación al cerrar con `sleep`, redimensionar, ñ y teclas
  muertas con teclado español, `yes | head -1000000` en 0,48 s (debug) con la UI
  respondiendo. Tests: 29 de `mergeon-terminal` (PTY real: entorno quitado,
  primer plano, selección, links OSC 8 y texto), uno de interfaz del panel (texto
  por IME, Ctrl+W al shell y no al atajo de la app, cierre al salir el shell) y
  los de atajos/paleta/sesión.

Pendiente tras la fase 1:

- Detectar el proceso en primer plano en Windows; prueba de ConPTY real en el CI
  de Windows (`windows_tests`, escrita pero solo corre allí).
- Ajustes del terminal (shell, tamaño de letra), `ruta:línea` → pestaña de
  archivo, aviso al pegar varias líneas. (~~Búsqueda en el scrollback~~: fase 5.)
- Las galerías necesitan ~9 s para el primer frame en Xvfb (compilación de
  shaders en debug): esperar eso antes de capturar.

## Estado de la fase 2 (estado local del agente, 2026-12-19)

- **Sin binario aparte.** El hook es el propio ejecutable de la app:
  `mergeon --agent-hook claude` se atiende al principio de `main`, antes de
  GPUI, así que no cambia el empaquetado en ningún sistema. Lee el JSON del
  hook por stdin, escribe `<spool>/<session_id>.json` de forma atómica
  (temporal + `rename`, directorio `0700` y archivo `0600` en Unix) y sale con
  código 0 sin escribir nada en stdout. Medido: ~5 ms por llamada en debug.
  Sin `MERGEON_AGENT_SPOOL` (fuera de un terminal de Mergeon), no hace nada.
- **`mergeon-agent`** (sin GPUI): `AgentState`/`AgentRecord`, traducción de los
  hooks de Claude Code (`claude::interpret`), clasificación del OSC 9 de Codex
  (`codex::classify`), spool, el settings de `claude --settings` y el comando
  de cada lanzador citado según el shell (POSIX, PowerShell, cmd).
- **Settings por binario.** Al arrancar, la app escribe
  `<datos>/agents/claude-settings-<hash de la ruta del ejecutable>.json` con
  los hooks de la tabla de abajo; los de otros binarios sin reescribir en 30
  días se borran (el AppImage cambia de ruta en cada arranque). El spool es
  `<datos>/agents/spool`.
- **Lanzadores.** El botón del robot, junto al `+`, abre una pestaña
  «Claude Code» o «Codex»: el shell del usuario, con el comando escrito como si
  se tecleara (`claude --settings '<archivo>'`, `codex -c tui.notifications=true
  -c tui.notification_method=osc9 -c tui.notification_condition=always`). Al
  salir del agente queda el shell. Cada shell recibe `MERGEON_TERMINAL_ID`
  (`<pid>-<n>`) y `MERGEON_AGENT_SPOOL`; Claude Code se los pasa a sus hooks.
- **Estado en la app.** `AppModel` sondea el spool cada 400 ms (huella barata:
  nombre, tamaño y mtime; sin `notify`) y solo cuenta las pestañas de su
  proceso. Codex no tiene hooks: el panel traduce su OSC 9 («Approval
  requested…» → te necesita; el resto → terminó) y Enter con Codex en primer
  plano → trabaja. Lo que pide atención queda «sin ver» hasta enfocar su
  pestaña con la ventana activa.
- **Fin de sesión.** `SessionEnd` borra el registro; cerrar la pestaña o que
  salga su shell también. Si una pestaña con estado se queda sin nada en primer
  plano (el agente se cayó o salió sin `SessionEnd`), su estado se borra a los
  ~2 s. Esto sustituye al `ppid` del plan.
- **Dónde se ve.** Punto en la pestaña del terminal (azul trabaja, ámbar te
  necesita, verde terminó sin ver, rojo error sin ver) con el motivo en el
  tooltip; robot del mismo color en la pestaña del repositorio con el estado más
  urgente de sus sesiones; notificación del sistema al pedir atención con la
  ventana sin foco (respeta el ajuste de notificaciones). Los terminales
  reportan el foco a los programas que lo piden (`CSI ? 1004 h`).
- **Verificado:** con Claude Code 2.1.346 real en la app (Xvfb): el lanzador
  arranca Claude con el settings, `SessionStart` deja `idle` con el id de la
  pestaña y `/exit` borra el registro; un `PermissionRequest` pinta el punto
  ámbar. Tests: 22 de `mergeon-agent` más una sesión entera hook por hook con
  payloads reales (`tests/fixtures/claude`, 14 eventos, comprueba que el prompt,
  la salida y la respuesta nunca llegan al spool), 3 de `AppModel` (spool,
  pestañas ajenas, visto, cierre, Codex, pestaña del repo, notificación sin
  foco) y uno de interfaz del panel (variables del shell, comando del lanzador
  citado, OSC 9 de Codex, agente que desaparece, cierre).

Pendiente tras la fase 2:

- ~~Un `claude` tecleado a mano en una pestaña no informa~~: con los hooks
  globales de la fase 4, sí.
- Windows: falta probar los hooks de verdad (Claude Code los corre con Git
  Bash; la ruta va con `/`) y detectar el primer plano, que también usa el
  aviso de agente desaparecido.
- Codex queda «trabajando» si se pulsa Enter sin mandar un turno (no hay
  señal de que no empezó).
- ~~Paleta y el resto de la fase 3~~: hecho en la fase 3.

## Estado de la fase 3 (integración con worktrees, Canvas y paleta, 2026-12-19)

- **Terminal y agente en un worktree.** El menú de cada worktree del sidebar
  tiene «Open terminal here», «Open Claude Code here» y «Open Codex here»: una
  pestaña del panel del repositorio con el shell en la carpeta del worktree
  (`TerminalPanel::open_tab_in`). El flujo de la aceptación queda así: *New
  worktree…* → clic derecho → *Open Claude Code here* → el punto ámbar avisa del
  permiso → al terminar, el worktree muestra sus cambios en el sidebar y en el
  Live Canvas (clic en su tarjeta: diff de la rama).
- **Pedidos al panel por el modelo.** La paleta, el sidebar y "ir al agente"
  no tocan vistas: `AppModel::request_terminal` / `focus_waiting_agent` dejan un
  `TerminalRequest` (abrir un shell o un agente en una carpeta, o enfocar una
  pestaña) y abren el panel; la vista del repositorio los recoge al observar
  el modelo (también al crearse).
- **Cada pestaña sabe de qué repositorio es** (`register_agent_terminal`, al
  abrirse): un agente en un worktree hermano (`/code/shop-feature` no está
  dentro de `/code/shop`) cuenta para el repositorio de su panel, no solo por
  prefijo del `cwd`.
- **Dónde se ve, además de la fase 2.** Robot del color del estado en la fila
  del worktree del sidebar y en su tarjeta del Live Canvas (normal y compacta),
  con el motivo en el tooltip. Cada sesión cuenta para el worktree más interno
  que contiene su `cwd` (`agent_attention_for_worktrees`); la regla de qué se
  muestra es una sola (`mergeon_agent::AgentMark`) para la pestaña del
  repositorio, el sidebar y el Canvas.
- **Refresco al terminar un turno.** Al pasar a terminado o error se relee el
  repositorio de la sesión (con HEAD y ramas: el agente pudo hacer commit) y se
  emite `AppEvent::AgentTurnEnded`: el Live Canvas se refresca y el sidebar
  relee si sus worktrees tienen cambios. El vigilante de archivos solo mira el
  repositorio activo; esto cubre los demás y los worktrees.
- **Paleta:** «New Claude Code terminal», «New Codex terminal» (repositorio
  activo) y «Go to waiting agent» (la sesión que te necesita o que terminó sin
  verse, en el repositorio que sea: lo activa, abre el panel y enfoca la
  pestaña).
- **Verificado en la app (Xvfb):** menú del worktree → terminal en su carpeta
  (una sola pestaña); con un estado inyectado por el hook real, robot ámbar en
  la fila del worktree, en la pestaña del repositorio y en la tarjeta del
  Canvas, y verde tras `Stop` con el foco fuera del terminal; un archivo creado
  durante el turno aparece en el worktree (punto y «1f» en el Canvas) al llegar
  `Stop`. Tests: 3 más de `AppModel` (pedidos, worktree hermano + fin de turno,
  ir al agente que espera), el menú de worktrees, disponibilidad de los
  comandos y la pestaña en otra carpeta en la prueba de interfaz del panel.

Pendiente tras la fase 3:

- *New worktree…* no ofrece lanzar el agente en el mismo paso (hoy: crear y
  luego *Open Claude Code here*).
- Hacer clic en la notificación del sistema no lleva todavía a la pestaña
  (la paleta sí: «Go to waiting agent»).
- Las tarjetas del Canvas no tienen menú contextual; el terminal en un worktree
  se abre desde el sidebar.

## Estado de la fase 4 (remoto y hooks globales, 2026-12-19)

- **Protocolo v3.** `ObserveSnapshot::agents` (con `#[serde(default)]`: un host
  v2 se lee con la lista vacía) y `ObserveEvent::AgentsUpdated { agents,
  timestamp_ms }`; `PROTOCOL_VERSION = 3`. Un cliente v2 ignora el campo y su
  lector de SSE descarta el evento que no entiende sin cortar el stream (test
  en `mergeon-observe`). Los registros viajan sin `terminal` (dato local) y,
  como siempre, sin prompt.
- **Host.** `HostConfig::agent_spool`: el `RepoWatcherHub` agrega las sesiones
  al snapshot inicial, al de recuperación tras un lag y a `GET .../snapshot`, y
  cada repositorio vigilado revisa el spool cada segundo (huella de archivos,
  worktrees y minuto) y manda `AgentsUpdated` cuando cambia su lista. **Filtro
  por exposición:** solo cuentan las sesiones cuyo `cwd` (canónico) está dentro
  del repositorio o de uno de sus worktrees, y un repositorio solo se vigila si
  el catálogo lo expone; nada de carpetas sueltas ni de repos fuera de las
  raíces (tests en `mergeon-remote-host::agents` y en el end-to-end, que
  además ve aparecer la sesión de un repo al pasar a `BrowseAll`). Sesiones sin
  cambios en 12 h no se mandan.
- **`mergeon-watch`.** `hooks install|uninstall|status [--state-dir]` escribe
  los hooks en `~/.claude/settings.json` (o `$CLAUDE_CONFIG_DIR`) con copia
  previa; el hook es `mergeon-watch --agent-hook claude [--state-dir …]` y
  escribe en `<state-dir>/agents/spool` (por defecto
  `~/.config/Mergeon/remote-watch/agents/spool`, junto al resto del estado del
  daemon, no en `~/.local/state`). Dentro de un terminal de la app escribe
  además en el spool de la app, así que una sola instalación sirve para las
  dos. `serve --no-agent-status` no manda estado (también en la unidad de
  systemd); el arranque dice si los hooks están instalados.
- **Host embebido de la app:** usa el spool de la app (sesiones de sus
  terminales).
- **Cliente.** La pestaña remota de la barra de título lleva el robot del
  agente más urgente (misma regla `AgentMark`; en remoto no hay «visto»: un fin
  se muestra hasta que la sesión cambia) y las tarjetas de worktree del Live
  Canvas remoto también. Con la ventana sin foco, una sesión remota que pasa a
  pedir atención manda una notificación del sistema («api (vps): Permission:
  Bash»).
- **Hooks globales en la app.** Paleta: «Install Claude Code hooks…» (con
  confirmación que explica la copia previa) y «Uninstall Claude Code hooks».
  El comando es `[ -z "$MERGEON_AGENT_SPOOL" ] || '<app>' --agent-hook claude`:
  fuera de un terminal de Mergeon no lanza nada. Entradas reconocidas por
  `--agent-hook`: instalar dos veces no duplica, desinstalar solo quita lo
  nuestro y un `settings.json` que no se entiende no se toca. Con los hooks
  globales, las pestañas «Claude Code» nuevas ya no pasan `--settings`.
- **Verificado:** `mergeon-watch hooks install/status/uninstall` con un HOME
  temporal (idempotente, copia previa, el hook propio del usuario intacto, un
  `PermissionRequest` por stdin queda en el spool); tests de host (filtro,
  snapshot), end-to-end (snapshot y `AgentsUpdated` solo del repo expuesto),
  compatibilidad v2, CLI, `AppModel` (instalar tras confirmar y desinstalar;
  pestaña remota y su notificación).

Pendiente tras la fase 4:

- Codex en el host no informa: su estado sale del OSC 9 que lee el panel de la
  app, y un daemon no tiene terminal.
- La app y `mergeon-watch` comparten la marca `--agent-hook`: instalar desde
  una reemplaza la instalación de la otra (la de `mergeon-watch` ya informa
  a la app; la de la app no informa al daemon).
- Sin prueba de interfaz de la pestaña remota con un host real (requiere
  Tailscale); el flujo host → cliente está cubierto por el end-to-end.

## Estado de la fase 5 (pulido, 2026-12-19)

- **Búsqueda en el scrollback.** `Ctrl+Shift+F` (`⌘F` en macOS) con el foco en
  el terminal abre una barra arriba a la derecha (con una línea seleccionada,
  la busca). Busca texto literal en todo el historial con el motor de
  alacritty (`RegexSearch` con el texto escapado; sin distinguir mayúsculas
  salvo que la búsqueda tenga alguna), desde abajo: Enter va a la anterior,
  Shift+Enter a la siguiente (y da la vuelta), Escape cierra. Las coincidencias
  a la vista se marcan y la actual más fuerte; «No results» si no hay. Mientras
  la barra está abierta, lo tecleado y lo pegado van a ella y no al shell. En
  el resto de la app `Ctrl+Shift+F` sigue siendo Fetch.
- **Marcas de comando (OSC 133).** Con un shell que las emite (fish 4, y bash y
  zsh con la integración de más abajo), cada comando lleva una raya en el margen
  izquierdo: gris mientras corre, verde si salió con 0 y roja si falló.
  `Ctrl+Shift+↑/↓` (`⌘↑/↓`) salta al comando anterior o siguiente (y, sin más,
  al final). Las marcas viven en la rejilla: un carácter de ancho cero privado
  en la columna 0 de la línea del prompt, que se mueve con el historial y el
  reflujo y no se pinta, no se copia ni se busca. Para ubicarlas, el tap del
  bucle de la PTY pasa los bytes a alacritty en trozos y aplica cada marca con
  el cursor donde la emitió el shell.
- **Arrastrar archivos.** Soltar archivos del sistema sobre un terminal pega
  sus rutas citadas para el shell de la pestaña (POSIX, PowerShell o cmd),
  separadas por espacios.
- **Dividir el panel.** El botón de columnas de la cabecera o `Ctrl+Shift+D`
  (`⌘D`) abre un terminal al lado del activo, en su misma carpeta (hasta
  cuatro). Cada uno sigue siendo una pestaña (su estado de agente, su cierre);
  la activa lleva una raya arriba, el clic en un terminal lo activa y elegir
  una pestaña que no está a la vista ocupa el lugar de la activa. Cerrar uno lo
  saca de la división y el foco pasa al vecino.
- **Verificado en la app (Xvfb):** marcas verde y roja de un script con OSC
  133, salto al comando anterior, búsqueda con la coincidencia actual y «No
  results», `Ctrl+Shift+F` sin disparar Fetch y división con el foco en el
  terminal nuevo. Tests: marcas (estado, salto, copia sin la marca) y búsqueda
  (orden, literal, mayúsculas, apagado) con PTY real en `mergeon-terminal`;
  prueba de interfaz del panel con división por atajo, máximo de cuatro,
  búsqueda que no llega al shell y cierre de un terminal dividido; citado de
  rutas soltadas.

Pendiente tras la fase 5:

- Bash y zsh no emiten OSC 133 sin integración de shell: Mergeon no la inyecta
  (como VS Code) y por ahora no hay marcas con su configuración por defecto.
- Los atajos del terminal no están en la chuleta de atajos (*Keyboard
  shortcuts*, `Ctrl+/`): la búsqueda es `Ctrl+Shift+F` fuera de macOS y `⌘F` en macOS, y
  la chuleta solo sabe de combos con `mod`.
- La división no se guarda en la sesión ni se redimensiona arrastrando; las
  rutas que se arrastran desde la propia app (sidebar, cambios) no se sueltan
  en el terminal.

## Arquitectura

```
mergeon (cáscara)        panel inferior en RepositoryWorkspaceView, atajos, paleta
   │
mergeon-view-terminal    TerminalView + TerminalElement + mapeo de teclas (GPUI)
   │
mergeon-app              estado de los agentes en AppModel (spool + Codex)
   │
mergeon-terminal         PTY, hilo lector, Term, escáner OSC, resize, input (sin GPUI)
mergeon-agent            AgentState, traducción de hooks, spool, lanzadores, el
                         hook de `mergeon --agent-hook claude` (sin GPUI)
   │
mergeon-remote-host      lee el spool del host → ObserveEvent::AgentsUpdated (protocolo v3)
```

## Terminal

- **Proceso.** Unix: `$SHELL -l -i` en el cwd del repo o worktree. Windows:
  `pwsh` o `powershell` (Git Bash como opción). Entorno: `TERM=xterm-256color`,
  `COLORTERM=truecolor`, `TERM_PROGRAM=Mergeon`, `MERGEON_TERMINAL_ID`,
  `MERGEON_AGENT_SPOOL`, `MERGEON_HOOK`. Se quitan las variables internas de
  Mergeon (askpass, tokens efímeros del runner).
- **Hilo lector.** Lee la PTY, pasa los bytes por un escáner `vte` mínimo (OSC
  9/777 notificaciones, 133 marcas de prompt, 0/2 título) y luego por el
  `Processor` de alacritty. Avisa a la UI con un flag `dirty` agrupado por frame;
  un terminal oculto parsea pero no pinta. Scrollback por defecto: 10.000 líneas.
- **Render.** Celdas agrupadas en text runs por línea, fondos, cursor y
  selección; colores del tema de `mergeon-ui` (paleta ANSI clara y oscura).
  IME, selección con ratón, bracketed paste, mouse reporting, resize, búsqueda en
  el scrollback. Links solo con Ctrl/Cmd+clic; `ruta:línea` abre la pestaña de
  archivo de Mergeon.
- **Cierre.** Cerrar una pestaña con un hijo vivo pide confirmación; al salir de
  la app se envía SIGHUP con timeout.
- **Persistencia.** `RepositoryWorkspace` guarda la disposición (pestañas, cwd,
  lanzador, título), nunca el scrollback. Al restaurar no se relanzan agentes.

## Estado del agente

**`mergeon --agent-hook claude`** (el ejecutable de la app, que atiende el
hook antes de arrancar GPUI): recibe el JSON del hook por stdin (`session_id`,
`cwd`, `hook_event_name`…) y escribe de forma atómica
`<spool>/<session_id>.json` con `{agent, session, state, reason, cwd, terminal, ts}`.
Fase 2: este reemplaza al binario `mergeon-hook` del plan original.

Reglas duras:

- **Nada en stdout**: en `SessionStart` y `UserPromptSubmit` Claude Code agrega
  el stdout al contexto del modelo.
- Siempre código 0 y menos de 10 ms (`PostToolUse` corre en cada herramienta).
- Sin spool configurado, sale sin hacer nada.
- Una sesión muerta sin `SessionEnd` se detecta porque su pestaña ya no tiene
  nada en primer plano (en vez del `ppid` del plan original).

| Evento de Claude Code | Estado |
|---|---|
| `SessionStart` | Idle |
| `UserPromptSubmit`, `PostToolUse`, `PostToolUseFailure` | Working |
| `PermissionRequest`, `PreToolUse` (`AskUserQuestion`, `ExitPlanMode`), `Notification` (`permission_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input`) | NeedsInput(motivo) |
| `Stop` | Finished (sin ver hasta enfocar el terminal) |
| `StopFailure` | Error |
| `SessionStart` con `source: compact`, `Notification` `idle_prompt`, otras herramientas | sin cambio |
| `SessionEnd`, pestaña sin primer plano, salida de la PTY | se elimina |

Los nombres de eventos se comprobaron contra Claude Code 2.1.346; el parser
tolera eventos desconocidos.

- **Codex:** el lanzador agrega `-c tui.notifications=true` (emite OSC 9, que
  el escáner traduce). Fuera del terminal de Mergeon, `notify` de `config.toml`
  puede llamar al helper.
- **Otros agentes:** OSC 9/777 y bell como respaldo genérico.

`AppModel` (en `mergeon-app`, `agents.rs`) sondea el spool cada 400 ms,
resuelve cada `cwd` a su repositorio y publica el estado a las vistas.

## Dónde se ve

- Punto en la pestaña del terminal (azul trabaja, ámbar te necesita, verde
  terminó sin ver) y título dinámico.
- Pestaña del repo: el estado más urgente entre sus sesiones.
- Live Canvas y sección Worktrees del sidebar: punto en el hub del worktree.
- Notificación de escritorio (`desktop_notifications.rs`) para NeedsInput y
  Finished, solo sin foco.
- Paleta: "Go to waiting agent", "New Claude Code terminal", "New Codex
  terminal" (fase 3).
- Al llegar `Stop`, refresco inmediato del repositorio, el Canvas y los
  worktrees del sidebar (fase 3).

## Remote Watch (protocolo v3)

- `mergeon-watch hooks install [--state-dir <dir>]` instala los hooks de
  Claude Code en el host con el spool en `<state-dir>/agents/spool` (ver el
  estado de la fase 4).
- El daemon vigila el spool, filtra por exposición (solo repos ya expuestos y
  sus worktrees) y emite `ObserveEvent::AgentsUpdated { agents }`, también en
  el snapshot.
- `PROTOCOL_VERSION = 3`; un cliente v2 lo ignora.
- `reason` truncado a ~120 caracteres, nunca el prompt; `--no-agent-status`
  lo desactiva en el daemon.

## Seguridad

- OSC 52 (escribir el portapapeles) desactivado por defecto o con confirmación.
- Títulos y textos de OSC sanitizados (control, longitud).
- Settings generados y spool con permisos `0600` en el directorio de datos.
- Links nunca con clic simple; se muestra la URL antes de abrirla.
- Aviso opcional al pegar varias líneas sin bracketed paste.

## Fases

| Fase | Entregable | Aceptación |
|---|---|---|
| 0. Spike | `mergeon-terminal` + galería: shell real renderizada en GPUI, con teclado | `htop`, `vim` y `claude` sin artefactos; compila en CI Linux, macOS y Windows |
| 1. Terminal MVP | Panel inferior, pestañas, tema, selección/pegado, scroll, resize, IME, links, ajustes; los 3 sistemas | `yes \| head -1000000` sin congelar la UI; tests de teclas y PTY real |
| 2. Estado local | `mergeon-agent`, `mergeon --agent-hook`, lanzadores, puntos, notificaciones, OSC 9 de Codex | Fixtures de cada hook; helper < 10 ms sin stdout; funciona en Windows |
| 3. Integración | Worktree + agente, puntos en Canvas y sidebar, paleta, refresco al `Stop` | Flujo "nuevo worktree → Claude → permiso → revisar diff" |
| 4. Remoto | `hooks install`, spool en el daemon, protocolo v3, UI remota | Cliente v2 intacto; filtro por exposición con test |
| 5. Pulido | Splits, OSC 133, arrastrar archivos, búsqueda en scrollback | — |

## Riesgos

| Riesgo | Mitigación |
|---|---|
| API de `gpui-pre 0.3.7` distinta del Zed actual al portar el element | La fase 0 lo valida; portar desde el commit de Zed de la misma época |
| Rarezas de ConPTY | Windows sigue marcado beta como el resto de esa build |
| Cambios en los hooks de Claude Code | Parser tolerante, fixtures versionados, respaldo OSC/bell |
| Tocar `~/.claude/settings.json` | Opt-in, respaldo, entradas marcadas, `uninstall`; por defecto `--settings` |

## Integración con bash y zsh (2026-12-25)

`mergeon-terminal/src/shell_integration.rs` hace que bash y zsh emitan OSC 133
sin tocar los archivos del usuario. Los scripts van dentro del ejecutable y se
escriben en `<datos>/shell` al abrir un terminal, solo si cambiaron.

- **bash ≥ 4.4:** `bash --posix -l` con `ENV` apuntando a `integration.bash`. En
  modo POSIX bash lee solo ese archivo, que vuelve al modo normal y carga
  `/etc/profile` y el perfil del usuario. Se prefirió a `--init-file` porque el
  shell sigue siendo de login de verdad (`shopt login_shell`, `~/.bash_logout`).
  Hay que deshacer lo que el modo POSIX cambia al arrancar: `inherit_errexit`,
  `HISTFILE` y `MAILCHECK`.
- **zsh:** `ZDOTDIR` apunta a `<datos>/shell/zsh`, cuyo `.zshenv` lo devuelve a
  su valor antes de cargar los del usuario.
- **Prompt.** `A` y `B` envuelven `PS1` en cada prompt, después de los temas;
  `C` sale de `PS0` o `preexec` y `D` solo si hubo un comando. Se conserva `$?`
  para los hooks del usuario.
- **Marcas que sobran.** Un prompt nuevo sin `C` de por medio (Enter en vacío,
  Ctrl+C, repintado) borra la marca anterior; si el shell repintó la línea al
  ejecutar (prompt transitorio), `C` la vuelve a poner.
- **No se integran:** el bash 3.2 de Apple (no lee `ENV`), otros shells, un shell
  con argumentos propios y Windows. `MERGEON_SHELL_INTEGRATION=off` en el archivo
  de configuración del shell la apaga. `VTE_VERSION` ya no llega al shell: el
  `vte.sh` de Fedora emitiría sus propias marcas.
- **Verificado en contenedores:** bash 3.2 (sin marcas, por lo demás normal),
  4.4, 5.0 y 5.3; zsh 5.9; starship, bash-preexec, oh-my-zsh y powerlevel10k con
  prompt transitorio. Comparado con un `bash -l` normal (`shopt`, `set -o`,
  `bind`, variables, funciones), solo difiere en lo que la integración agrega.
