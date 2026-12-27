#!/usr/bin/env bash
# Comprueba el zip de macOS como lo recibe quien lo descarga: lo descomprime,
# revisa la firma y abre la app unos segundos. Falla si no arranca o se cierra.
#
#   native/packaging/macos/smoke-test.sh <zip> [captura.png]
#
# No prueba Gatekeeper: aquí el zip no lleva la marca de cuarentena que pone el
# navegador. Compatible con bash 3.2 (el de macOS).
set -euo pipefail

ZIP="${1:?falta el zip}"
SHOT="${2:-}"
SECONDS_ALIVE="${SMOKE_SECONDS:-15}"

WORK="$(mktemp -d)"
PID=""
cleanup() {
  if [ -n "$PID" ]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

ditto -x -k "$ZIP" "$WORK/app"
APP="$WORK/app/Mergeon.app"
[ -d "$APP" ] || { echo "::error::El zip no lleva Mergeon.app en la raíz"; exit 1; }
codesign --verify --deep --strict --verbose=2 "$APP"
lipo -archs "$APP/Contents/MacOS/mergeon"

# Con una carpeta personal propia: ni lee ni deja configuración en la máquina.
mkdir -p "$WORK/home"
HOME="$WORK/home" "$APP/Contents/MacOS/mergeon" > "$WORK/log" 2>&1 &
PID=$!
elapsed=0
while [ "$elapsed" -lt "$SECONDS_ALIVE" ]; do
  sleep 1
  elapsed=$((elapsed + 1))
  if ! kill -0 "$PID" 2>/dev/null; then
    status=0
    wait "$PID" || status=$?
    PID=""
    echo "::error::Mergeon se cerró a los $elapsed s (código $status)"
    cat "$WORK/log"
    exit 1
  fi
done
if [ -n "$SHOT" ]; then
  screencapture -x "$SHOT" || echo "sin captura de pantalla"
fi
cat "$WORK/log"
echo "Mergeon sigue abierta tras $SECONDS_ALIVE s."
