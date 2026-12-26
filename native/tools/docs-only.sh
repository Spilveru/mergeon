#!/usr/bin/env bash
# Dice si entre dos commits solo cambiaron archivos `.md`: escribe `true` o
# `false`. Lo usa ci.yml para no compilar en un PR de solo documentación.
#
#   native/tools/docs-only.sh <base> <head>
set -euo pipefail

# --no-renames: mover `a.rs` a `a.md` cuenta también como borrar `a.rs`.
files="$(git -c core.quotePath=false diff --no-renames --name-only "${1:?falta la base}" "${2:?falta el head}")"
if [ -n "$files" ] && ! grep -qv '\.md$' <<< "$files"; then
  echo true
else
  echo false
fi
