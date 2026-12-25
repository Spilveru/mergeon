#!/usr/bin/env bash
# Espera a que las pruebas de Linux de "Quality" (ci.yml) pasen para un commit.
# Sale con 0 si pasaron y con 1 si fallaron, se cancelaron, no hay ninguna
# ejecución o no terminan a tiempo.
#
#   GH_REPO=dueño/repo native/packaging/require-quality.sh <sha completo>
#
# Mira el job, no la ejecución: una lanzada a mano con windows_only termina
# bien sin haber pasado por Linux. Las de pull request no cuentan: prueban la
# mezcla con la rama destino, no el commit.
set -euo pipefail

SHA="${1:?falta el commit}"
: "${GH_REPO:?falta GH_REPO}"
JOB="Linux (fmt, clippy, tests)"
# Segundos: entre consultas, para que aparezca la ejecución y en total.
INTERVAL="${QUALITY_INTERVAL:-30}"
APPEAR="${QUALITY_APPEAR:-600}"
TIMEOUT="${QUALITY_TIMEOUT:-5400}"

# Una línea por ejecución: "<id> <estado del job>", con el estado `success`,
# `pending` o lo que dijo GitHub (`failure`, `cancelled`, `skipped`…).
states() {
  local runs id status result
  runs="$(gh api "repos/$GH_REPO/actions/workflows/ci.yml/runs?head_sha=$SHA&per_page=50" \
    --jq '.workflow_runs[] | select(.event == "push" or .event == "workflow_dispatch") | "\(.id) \(.status)"')" || return 1
  while read -r id status; do
    [ -n "$id" ] || continue
    result="$(JOB="$JOB" gh api "repos/$GH_REPO/actions/runs/$id/jobs?per_page=100" \
      --jq '.jobs[] | select(.name == env.JOB) | if .status == "completed" then .conclusion else "pending" end')" || return 1
    if [ -z "$result" ]; then
      # Sin el job todavía (en cola) o cancelada antes de crearlo.
      if [ "$status" = "completed" ]; then result="missing"; else result="pending"; fi
    fi
    echo "$id $result"
  done <<< "$runs"
}

fail() {
  echo "::error::$1"
  echo "El release se queda en borrador. Cuando \"$JOB\" pase en $SHA, vuelve a"
  echo "lanzar los jobs fallidos de este workflow. Para probarlo de nuevo:"
  echo "  gh run rerun <id de Quality>   # o, si no hay ninguna:"
  echo "  gh workflow run ci.yml --ref <tag>"
  exit 1
}

last=""
while true; do
  # Un fallo de red o de la API no es un fallo de las pruebas: se reintenta.
  if current="$(states)"; then
    if [ "$current" != "$last" ]; then
      echo "Quality en $SHA: ${current:-ninguna ejecución}"
      last="$current"
    fi
    if grep -q ' success$' <<< "$current"; then
      echo "\"$JOB\" pasó en $SHA."
      exit 0
    fi
    if [ -z "$current" ]; then
      [ "$SECONDS" -lt "$APPEAR" ] || fail "No hay ninguna ejecución de Quality para $SHA."
    elif ! grep -q ' pending$' <<< "$current"; then
      fail "\"$JOB\" no pasó en $SHA."
    fi
  else
    echo "::warning::No se pudo consultar GitHub; se reintenta."
  fi
  [ "$SECONDS" -lt "$TIMEOUT" ] || fail "\"$JOB\" no terminó a tiempo en $SHA."
  sleep "$INTERVAL"
done
