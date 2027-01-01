#!/bin/sh
# Fake solvecraft-cli for the item-outputs e2e tests (e2e_item_outputs.rs).
#
# The worker drives the real CLI through four shapes; this script answers
# exactly those, so the flat-pattern and STEP outputs can be generated without
# a CAD kernel. Start the test server with:
#
#   PDM_SOLVECRAFT_CLI=<repo>/apps/pdm-server/tests/fixtures/fake-outputs-cli.sh
#
#   eval <file>                                  -> measurements JSON on stdout
#   snapshot|render <in> ... --out <png> ...     -> a placeholder "PNG" at --out
#   run <in> --out <file> [--quiet]              -> STEP or OBJ bytes at --out
#   run <script.json> --in <design> [--results --timings --json-out <f>]
#                                                -> sheet.export_dxf: the DXF
#                                                   at the path the script names,
#                                                   and with --json-out the JSON
#                                                   report (a design holding the
#                                                   text REBUILT-TEST reports one
#                                                   rebuilt body)
#   run <script.json> --results --json-out <f>   -> drawing.pdf (drawing_pdf.rs):
#                                                   an export script (it holds
#                                                   "drawing.export") writes a fake
#                                                   PDF at its export path; any other
#                                                   script writes the inspect results
set -u

cmd="${1:-}"
shift 2>/dev/null || true

case "$cmd" in
  eval)
    # No sheet-metal features in the design, so the worker does not queue an
    # automatic flat-pattern job: the tests generate explicitly.
    echo '{}'
    ;;
  snapshot|render)
    out=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --out) out="${2:-}"; shift 2 ;;
        *) shift ;;
      esac
    done
    if [ -n "$out" ]; then
      printf 'fakepng' > "$out"
    fi
    ;;
  run)
    in=""
    out=""
    design=""
    results=""
    json_out=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --out) out="${2:-}"; shift 2 ;;
        --in) design="${2:-}"; shift 2 ;;
        --results) results=1; shift ;;
        --json-out) json_out="${2:-}"; shift 2 ;;
        --timings|--quiet) shift ;;
        *) if [ -z "$in" ]; then in="$1"; fi; shift ;;
      esac
    done
    if [ -n "$out" ]; then
      # `run <file> --out <file>`: the conversion (cad.convert) and the model
      # export (preview.model) pick the format from the output extension. The
      # input's size rides along as a comment, so designs of different sizes
      # produce different bytes (and different blobs).
      n=$(wc -c < "$in" 2>/dev/null | tr -d ' ')
      case "$out" in
        *.step|*.STEP) printf 'ISO-10303-21;\nEND-ISO-10303-21;\n/* %s bytes */\n' "$n" > "$out" ;;
        *.obj|*.OBJ) printf '# fake obj\n# %s bytes\n' "$n" > "$out" ;;
        *) echo "fake-cli: unknown output $out" >&2; exit 1 ;;
      esac
    elif [ -n "$results" ] && [ -n "$json_out" ] && [ -n "$in" ] && [ -z "$design" ]; then
      # `run <script.json> --results --json-out <file>`: the drawing.pdf job.
      # An export script names its PDF path in drawing.export; the last
      # "path" in the file is that path. Any other script is the read: the
      # results are one array, read at the index the worker expects.
      if grep -q '"drawing.export"' "$in"; then
        path=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$in" | tail -1)
        if [ -z "$path" ]; then
          echo "fake-cli: export script names no output path" >&2
          exit 1
        fi
        if ! {
          printf '%%PDF-1.4\n%% fake drawing\n'
          cksum < "$in"
        } > "$path"; then
          echo "fake-cli: cannot write $path" >&2
          exit 1
        fi
        printf '[]\n' > "$json_out"
      else
        printf '%s\n' '[{"drawing_file":{"drawing":"d1"}},{"id":"d1","sheets":[{"id":"sh1","name":"Sheet 1","title_block":{"cells":[{"name":"revision","kind":{"text":{}}},{"name":"approved_by","kind":{"text":{}}},{"name":"document_status","kind":{"text":{}}}]}}]},{"id":"d1","sheets":[{"id":"sh1","name":"Sheet 1","title_block":{"cells":[{"name":"revision","kind":{"text":{}}},{"name":"approved_by","kind":{"text":{}}},{"name":"document_status","kind":{"text":{}}}]}}]},{"links":[]}]' > "$json_out"
      fi
    elif [ -n "$design" ] && [ -n "$in" ]; then
      # `run <script.json> --in <design>`: the sheet.flat-pattern job. Write
      # the flat-pattern DXF to the path the script's export command names.
      # The design's size shifts the line's coordinates, so designs of
      # different sizes produce different DXFs (and different blobs).
      path=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' "$in" | head -1)
      if [ -z "$path" ]; then
        echo "fake-cli: script names no output path" >&2
        exit 1
      fi
      n=$(wc -c < "$design" 2>/dev/null | tr -d ' ')
      x=$(( ${n:-0} % 997 ))
      y=$(( x + 100 ))
      printf '0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n0\n10\n%s\n20\n0\n11\n%s\n21\n0\n0\nENDSEC\n0\nEOF\n' \
        "$x" "$y" > "$path"
      # With --json-out, the export also writes SolidCraft's JSON report. A
      # design that holds REBUILT-TEST reports one rebuilt body.
      if [ -n "$json_out" ]; then
        if grep -q REBUILT-TEST "$design" 2>/dev/null; then
          printf '%s' '{"results":[],"timings":[],"total_ms":0,"rebuilt_differently":["Panel came out differently when this version of SolidCraft rebuilt the design (its corner at (0.000, 0.000, 0.000) moved or is gone; volume 1.000 mm³ saved, 1.000 mm³ rebuilt): the rebuilt body is used"]}' > "$json_out"
        else
          printf '%s' '{"results":[],"timings":[],"total_ms":0}' > "$json_out"
        fi
      fi
    else
      echo "fake-cli: unsupported run shape" >&2
      exit 1
    fi
    ;;
  *)
    echo "fake-cli: unknown command $cmd" >&2
    exit 1
    ;;
esac