#!/bin/sh
# A stand-in for solidcraft-cli for e2e runs: no CAD kernel, just enough to
# drive the PDM's conversion and flat-pattern jobs end to end.
#
# The server under test must be started with PDM_SOLVECRAFT_CLI pointing here,
# e.g. from the repository root:
#   PDM_SOLVECRAFT_CLI=$PWD/apps/pdm-server/tests/fixtures/fake-solidcraft-cli.sh
#
# What it answers:
# - `run <in> --save <out>` (the STEP restatement): placeholder design bytes.
# - `run <script> --in <design> --results` (the worker's probes): the sheet-metal probe
#   fails like a restated design ("no sheet metal body"), while the measure and
#   face probes name one body with a flat +Z top face.
# - `run <script> --in <design> --results --timings --json-out <report>` (the export):
#   writes the fixture flat pattern — outline, a cut-out and a 6.35 mm top pocket
#   (19 - 12.65) — to the script's "path", in the layers SolidCraft's
#   sheet.export_dxf writes. It also writes an empty JSON report (no rebuilt
#   texts) to the --json-out path.
# - anything else: an empty JSON report, so optional jobs skip or fail cleanly.
cmd="$1"; shift
script=""
out=""
report=""
while [ $# -gt 0 ]; do
  case "$1" in
    --save) out="$2"; shift 2 ;;
    --in|--out) shift 2 ;;
    --json-out) report="$2"; shift 2 ;;
    --quiet|--results|--timings) shift ;;
    *) script="$1"; shift ;;
  esac
done
case "$cmd" in
  run)
    if [ -n "$script" ] && grep -q "sheet.flat_pattern" "$script" 2>/dev/null; then
      echo "error: there is no sheet metal body" >&2
      exit 1
    fi
    if [ -n "$script" ] && grep -q "inspect.measure" "$script" 2>/dev/null; then
      echo '[{"bodies":[{"name":"Panel","bbox":{"min":[0,0,0],"max":[150,100,19]}}],"body_count":1}]'
      exit 0
    fi
    if [ -n "$script" ] && grep -q "model.faces" "$script" 2>/dev/null; then
      echo '[{"body":"Panel","faces":[{"surface_type":"plane","plane_normal":[0,0,1],"area":14242.9,"point":[10,10,19]}]}]'
      exit 0
    fi
    if [ -n "$script" ] && grep -q "sheet.export_dxf" "$script" 2>/dev/null; then
      target=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$script")
      [ -n "$target" ] || exit 2
      cat > "$target" <<'DXF'
0
SECTION
2
TABLES
0
TABLE
2
LAYER
0
LAYER
2
OUTLINE
70
0
0
LAYER
2
CUT
70
0
0
LAYER
2
POCKET_TOP_Z12.650000_TO_19.000000_MM
70
0
0
ENDTAB
0
ENDSEC
0
SECTION
2
ENTITIES
0
LINE
8
OUTLINE
10
0
20
0
11
150
21
0
0
LINE
8
OUTLINE
10
150
20
0
11
150
21
100
0
LINE
8
OUTLINE
10
150
20
100
11
0
21
100
0
LINE
8
OUTLINE
10
0
20
100
11
0
21
0
0
LINE
8
CUT
10
30
20
30
11
40
21
30
0
LINE
8
POCKET_TOP_Z12.650000_TO_19.000000_MM
10
60
20
40
11
90
21
40
0
ENDSEC
0
EOF
DXF
      if [ -n "$report" ]; then
        printf '%s' '{"results":[],"timings":[],"total_ms":0}' > "$report"
      fi
      exit 0
    fi
    if [ -n "$out" ]; then
      printf 'e2e restated design' > "$out"
      exit 0
    fi
    ;;
esac
echo '{}'
exit 0