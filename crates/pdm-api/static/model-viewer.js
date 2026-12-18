/* Interactive 3D model viewer for the PDM portal — vendored vanilla JS + WebGL,
   no build step and no dependencies (the spec in docs/worker-jobs-spec.md §2.2
   asks for exactly this: vendored code, not a library).

   It loads a Wavefront OBJ mesh (what the worker's `preview.model` job exports
   via `solvecraft-cli run --out model.obj`) and gives the portal a real review
   surface:

   - orbit / pan / zoom (pointer events, pinch on touch), fit-to-view,
     standard views (Front / Top / Right / Iso) and an axis gizmo;
   - a bounding-box overlay with W/H/D dimension labels, and a dimensions
     callback for the portal's panel (the mesh's own bounding box; mass, volume
     and body count come from `design.analyze` and are shown beside it);
   - point-to-point measurement: click two points on the model, get the
     distance; several measurements can be kept and cleared at once.

   The up axis defaults to Z (the CAD convention the SolidCraft exports follow);
   the "Up" button switches to Y for anything exported Y-up.

   Usage (from app.js):

     const viewer = PdmModelViewer.mount(container, {
       text: objText,                       // the OBJ file's text
       onStatus(msg),                       // load/error text for the host's hint
       onDims(dims),                        // { extents, bbox, triangles, vertices }
       onMeasures(list),                    // [{ a, b, dist }] for the panel
     });
     viewer.dispose();                      // removes canvas, labels and listeners

   `mount` returns null when WebGL is unavailable (the host falls back to the
   rendered PNG). The pure pieces — OBJ parsing, bounding box, ray picking and
   the dimension formatter — are exported so the UI tests can run them in Node. */
"use strict";
(() => {

// ── vectors and matrices (column-major, WebGL style) ───────────────────────
const v3 = {
  sub: (a, b) => [a[0] - b[0], a[1] - b[1], a[2] - b[2]],
  add: (a, b) => [a[0] + b[0], a[1] + b[1], a[2] + b[2]],
  scale: (a, s) => [a[0] * s, a[1] * s, a[2] * s],
  dot: (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2],
  cross: (a, b) => [
    a[1] * b[2] - a[2] * b[1],
    a[2] * b[0] - a[0] * b[2],
    a[0] * b[1] - a[1] * b[0],
  ],
  len: a => Math.sqrt(v3.dot(a, a)),
  norm(a) {
    const n = v3.len(a);
    return n > 1e-12 ? [a[0] / n, a[1] / n, a[2] / n] : [0, 0, 0];
  },
  // Rodrigues: rotate v around the unit axis k by angle a.
  rot(v, k, a) {
    const c = Math.cos(a), s = Math.sin(a);
    const kv = v3.cross(k, v);
    const kd = v3.dot(k, v);
    return [
      v[0] * c + kv[0] * s + k[0] * kd * (1 - c),
      v[1] * c + kv[1] * s + k[1] * kd * (1 - c),
      v[2] * c + kv[2] * s + k[2] * kd * (1 - c),
    ];
  },
};

function mat4Perspective(fovY, aspect, near, far) {
  const f = 1 / Math.tan(fovY / 2);
  const out = new Float32Array(16);
  out[0] = f / aspect;
  out[5] = f;
  out[10] = (far + near) / (near - far);
  out[11] = -1;
  out[14] = (2 * far * near) / (near - far);
  return out;
}

function mat4Ortho(l, r, b, t, n, f) {
  const out = new Float32Array(16);
  out[0] = 2 / (r - l);
  out[5] = 2 / (t - b);
  out[10] = -2 / (f - n);
  out[12] = -(r + l) / (r - l);
  out[13] = -(t + b) / (t - b);
  out[14] = -(f + n) / (f - n);
  out[15] = 1;
  return out;
}

// A camera basis that stays valid when looking along the up axis: pick the
// first candidate hint not parallel to `forward`.
function upHintFor(forward, hint) {
  if (Math.abs(v3.dot(forward, v3.norm(hint))) < 0.999) return hint;
  for (const c of [[0, 0, 1], [0, 1, 0], [1, 0, 0]]) {
    if (Math.abs(v3.dot(forward, c)) < 0.9) return c;
  }
  return [0, 1, 0];
}

// lookAt: the eye looks at the target; `up` hints the screen up.
function mat4LookAt(eye, target, up) {
  const z = v3.norm(v3.sub(eye, target));
  const x = v3.norm(v3.cross(upHintFor(z, up), z));
  const y = v3.cross(z, x);
  const out = new Float32Array(16);
  out[0] = x[0]; out[4] = x[1]; out[8] = x[2]; out[12] = -v3.dot(x, eye);
  out[1] = y[0]; out[5] = y[1]; out[9] = y[2]; out[13] = -v3.dot(y, eye);
  out[2] = z[0]; out[6] = z[1]; out[10] = z[2]; out[14] = -v3.dot(z, eye);
  out[15] = 1;
  return out;
}

// Rotation-only lookAt (the eye sits at the origin): the gizmo's view matrix.
// `forward` points from the eye towards what it looks at.
function mat4ViewRot(forward, up) {
  const z = v3.norm(v3.scale(forward, -1));
  const x = v3.norm(v3.cross(upHintFor(z, up), z));
  const y = v3.cross(z, x);
  const out = new Float32Array(16);
  out[0] = x[0]; out[4] = x[1]; out[8] = x[2];
  out[1] = y[0]; out[5] = y[1]; out[9] = y[2];
  out[2] = z[0]; out[6] = z[1]; out[10] = z[2];
  out[15] = 1;
  return out;
}

function mat4Mul(a, b) {
  const out = new Float32Array(16);
  for (let c = 0; c < 4; c++) {
    for (let r = 0; r < 4; r++) {
      let s = 0;
      for (let k = 0; k < 4; k++) s += a[k * 4 + r] * b[c * 4 + k];
      out[c * 4 + r] = s;
    }
  }
  return out;
}

// World point → CSS pixels inside `rect`, or null when behind the camera.
function projectPoint(p, projView, rect) {
  const x = projView[0] * p[0] + projView[4] * p[1] + projView[8] * p[2] + projView[12];
  const y = projView[1] * p[0] + projView[5] * p[1] + projView[9] * p[2] + projView[13];
  const w = projView[3] * p[0] + projView[7] * p[1] + projView[11] * p[2] + projView[15];
  if (w <= 1e-9) return null;
  return [rect.x + ((x / w) * 0.5 + 0.5) * rect.w, rect.y + (0.5 - (y / w) * 0.5) * rect.h];
}

// ── OBJ parsing ─────────────────────────────────────────────────────────────
// A non-indexed triangle soup: every face corner becomes one vertex (position
// + normal). Meshes from CAD exports run to a few hundred thousand triangles;
// the simplicity beats an index buffer here. Faces referencing `vn` normals
// get those (smooth shading); faces without get flat normals computed once at
// load (the viewer does that, so `normals` is null here in that case).
// Polygon faces are fan-triangulated. Returns null when no triangles are found.
function parseOBJ(text) {
  const pos = [];
  const nrm = [];
  const faces = []; // each: array of { p, n } corner refs (pool indices)
  const lines = String(text).split(/\r?\n/);
  for (const line of lines) {
    if (!line || line.charCodeAt(0) === 35) continue; // empty or comment
    const t = line.trim().split(/\s+/);
    if (t[0] === "v") {
      const x = parseFloat(t[1]), y = parseFloat(t[2]), z = parseFloat(t[3]);
      if (Number.isFinite(x) && Number.isFinite(y) && Number.isFinite(z)) pos.push([x, y, z]);
    } else if (t[0] === "vn") {
      const x = parseFloat(t[1]), y = parseFloat(t[2]), z = parseFloat(t[3]);
      if (Number.isFinite(x) && Number.isFinite(y) && Number.isFinite(z)) nrm.push([x, y, z]);
    } else if (t[0] === "f") {
      const corners = [];
      let ok = true;
      for (let i = 1; i < t.length; i++) {
        const parts = t[i].split("/");
        const pi = parseInt(parts[0], 10);
        if (!Number.isFinite(pi)) { ok = false; break; }
        // OBJ indices are 1-based; negative counts from the end of the pool.
        const p = pi > 0 ? pi - 1 : pos.length + pi;
        let ni = null;
        if (parts.length > 2 && parts[2] !== "") {
          const q = parseInt(parts[2], 10);
          if (Number.isFinite(q)) ni = q > 0 ? q - 1 : nrm.length + q;
        }
        if (p < 0 || p >= pos.length) { ok = false; break; }
        if (ni !== null && (ni < 0 || ni >= nrm.length)) ni = null;
        corners.push({ p, n: ni });
      }
      if (ok && corners.length >= 3) faces.push(corners);
    }
    // o, g, s, mtllib, usemtl, l, vt, vp and the rest are ignored.
  }
  if (!faces.length) return null;
  const hasNormals = nrm.length > 0 && faces.every(f => f.every(c => c.n !== null));
  const triCount = faces.reduce((s, f) => s + f.length - 2, 0);
  const positions = new Float32Array(triCount * 9);
  const normals = hasNormals ? new Float32Array(triCount * 9) : null;
  const min = [Infinity, Infinity, Infinity];
  const max = [-Infinity, -Infinity, -Infinity];
  let o = 0;
  for (const f of faces) {
    for (let i = 1; i + 1 < f.length; i++) {
      for (const corner of [f[0], f[i], f[i + 1]]) {
        const p = pos[corner.p];
        positions[o] = p[0]; positions[o + 1] = p[1]; positions[o + 2] = p[2];
        if (normals) {
          const n = nrm[corner.n];
          normals[o] = n[0]; normals[o + 1] = n[1]; normals[o + 2] = n[2];
        }
        o += 3;
        for (let k = 0; k < 3; k++) {
          if (p[k] < min[k]) min[k] = p[k];
          if (p[k] > max[k]) max[k] = p[k];
        }
      }
    }
  }
  return { positions, normals, bbox: { min, max }, triangles: triCount, vertices: pos.length };
}

// ── bounding box ────────────────────────────────────────────────────────────
function meshBBox(positions) {
  const min = [Infinity, Infinity, Infinity];
  const max = [-Infinity, -Infinity, -Infinity];
  for (let i = 0; i < positions.length; i += 3) {
    for (let k = 0; k < 3; k++) {
      const v = positions[i + k];
      if (v < min[k]) min[k] = v;
      if (v > max[k]) max[k] = v;
    }
  }
  return { min, max, extents: [max[0] - min[0], max[1] - min[1], max[2] - min[2]] };
}

// Flat per-face normals for a soup without them (computed once, at load).
function flatNormals(positions) {
  const out = new Float32Array(positions.length);
  for (let i = 0; i < positions.length; i += 9) {
    const a = [positions[i], positions[i + 1], positions[i + 2]];
    const b = [positions[i + 3], positions[i + 4], positions[i + 5]];
    const c = [positions[i + 6], positions[i + 7], positions[i + 8]];
    const n = v3.norm(v3.cross(v3.sub(b, a), v3.sub(c, a)));
    for (let k = 0; k < 3; k++) {
      out[i + k] = n[0];
      out[i + 3 + k] = n[1];
      out[i + 6 + k] = n[2];
    }
  }
  return out;
}

// The 12 edges of the bounding box as line-segment vertex pairs.
function bboxEdges(box) {
  const { min: a, max: b } = box;
  const c = [
    [a[0], a[1], a[2]], [b[0], a[1], a[2]], [b[0], b[1], a[2]], [a[0], b[1], a[2]],
    [a[0], a[1], b[2]], [b[0], a[1], b[2]], [b[0], b[1], b[2]], [a[0], b[1], b[2]],
  ];
  const pairs = [
    [0, 1], [1, 2], [2, 3], [3, 0], // bottom face
    [4, 5], [5, 6], [6, 7], [7, 4], // top face
    [0, 4], [1, 5], [2, 6], [3, 7], // uprights
  ];
  const out = [];
  for (const [i, j] of pairs) out.push(c[i], c[j]);
  return out;
}

// ── ray picking (Möller–Trumbore) ──────────────────────────────────────────
// Nearest triangle hit of the ray (origin + t·direction, t > 0), or null.
function pickTriangle(positions, origin, direction) {
  const eps = 1e-9;
  let best = null;
  for (let i = 0; i < positions.length; i += 9) {
    const ax = positions[i], ay = positions[i + 1], az = positions[i + 2];
    const e1 = [positions[i + 3] - ax, positions[i + 4] - ay, positions[i + 5] - az];
    const e2 = [positions[i + 6] - ax, positions[i + 7] - ay, positions[i + 8] - az];
    const h = v3.cross(direction, e2);
    const a = v3.dot(e1, h);
    if (a > -eps && a < eps) continue;
    const f = 1 / a;
    const s = v3.sub(origin, [ax, ay, az]);
    const u = f * v3.dot(s, h);
    if (u < 0 || u > 1) continue;
    const q = v3.cross(s, e1);
    const v = f * v3.dot(direction, q);
    if (v < 0 || u + v > 1) continue;
    const t = f * v3.dot(e2, q);
    if (t > eps && (best === null || t < best.t)) {
      best = { t, point: v3.add(origin, v3.scale(direction, t)) };
    }
  }
  return best;
}

// ── formatting ──────────────────────────────────────────────────────────────
// A dimension in millimetres: whole numbers stay whole, small ones keep up to
// two decimals, and trailing zeros after the point go ("120", "12.5", "0.75").
function fmtDim(v) {
  if (!Number.isFinite(v)) return "?";
  const abs = Math.abs(v);
  const s = abs >= 100 ? v.toFixed(0) : abs >= 10 ? v.toFixed(1) : v.toFixed(2);
  return s.includes(".") ? s.replace(/0+$/, "").replace(/\.$/, "") : s;
}

// ── CSS colour → [r, g, b, a] with 0..255 / 0..1 components (the viewer
// follows the portal's themes through the CSS custom properties) ────────────
function cssColor(str, fallback) {
  const s = String(str || "").trim();
  let m = /^#([0-9a-f]{3,8})$/i.exec(s);
  if (m) {
    let h = m[1];
    if (h.length === 3) h = h.split("").map(c => c + c).join("");
    const n = parseInt(h.slice(0, 6), 16);
    const a = h.length >= 8 ? parseInt(h.slice(6, 8), 16) / 255 : 1;
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255, a];
  }
  m = /^rgba?\(([^)]+)\)$/i.exec(s);
  if (m) {
    const p = m[1].split(/[,/\s]+/).filter(Boolean).map(parseFloat);
    if (p.length >= 3 && p.slice(0, 3).every(Number.isFinite)) {
      return [p[0], p[1], p[2], p.length > 3 && Number.isFinite(p[3]) ? p[3] : 1];
    }
  }
  return fallback;
}

// ── the viewer ──────────────────────────────────────────────────────────────
const FOV = (45 * Math.PI) / 180;

// Standard views per up axis: the direction from the target to the eye, and
// the screen-up hint. Z is the CAD convention (the SolidCraft exports); Y is
// for anything exported Y-up.
function standardViews(upAxis) {
  const n = v3.norm;
  return upAxis === "y"
    ? {
        front: { dir: n([0, 0, 1]), up: [0, 1, 0] },
        top: { dir: n([0, 1, 0]), up: [0, 0, -1] },
        right: { dir: n([1, 0, 0]), up: [0, 1, 0] },
        iso: { dir: n([1, 1, 1]), up: [0, 1, 0] },
      }
    : {
        front: { dir: n([0, -1, 0]), up: [0, 0, 1] },
        top: { dir: n([0, 0, 1]), up: [0, 1, 0] },
        right: { dir: n([1, 0, 0]), up: [0, 0, 1] },
        iso: { dir: n([1, -1, 1]), up: [0, 0, 1] },
      };
}

const MESH_VS = `
attribute vec3 aPos;
attribute vec3 aNormal;
uniform mat4 uProj;
uniform mat4 uView;
varying vec3 vNormal;
void main() {
  vNormal = aNormal;
  gl_Position = uProj * uView * vec4(aPos, 1.0);
}`;

const MESH_FS = `
precision mediump float;
varying vec3 vNormal;
uniform vec3 uKey;
uniform vec3 uFill;
uniform vec3 uColor;
void main() {
  vec3 nv = normalize(vNormal);
  if (!gl_FrontFacing) nv = -nv;
  float key = max(dot(nv, uKey), 0.0);
  float fill = max(dot(nv, uFill), 0.0);
  float shade = 0.34 + 0.52 * key + 0.14 * fill;
  gl_FragColor = vec4(uColor * shade, 1.0);
}`;

const LINE_VS = `
attribute vec3 aPos;
uniform mat4 uProj;
uniform mat4 uView;
void main() { gl_Position = uProj * uView * vec4(aPos, 1.0); }`;

const LINE_FS = `
precision mediump float;
uniform vec4 uColor;
void main() { gl_FragColor = uColor; }`;

const POINT_VS = `
attribute vec3 aPos;
uniform mat4 uProj;
uniform mat4 uView;
void main() {
  gl_Position = uProj * uView * vec4(aPos, 1.0);
  gl_PointSize = 9.0;
}`;

const POINT_FS = `
precision mediump float;
uniform vec4 uColor;
void main() {
  vec2 d = gl_PointCoord - vec2(0.5);
  if (dot(d, d) > 0.25) discard;
  gl_FragColor = uColor;
}`;

function compile(gl, type, src) {
  const sh = gl.createShader(type);
  gl.shaderSource(sh, src);
  gl.compileShader(sh);
  if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(sh);
    gl.deleteShader(sh);
    throw new Error("shader: " + log);
  }
  return sh;
}

function program(gl, vs, fs) {
  const p = gl.createProgram();
  gl.attachShader(p, compile(gl, gl.VERTEX_SHADER, vs));
  gl.attachShader(p, compile(gl, gl.FRAGMENT_SHADER, fs));
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) {
    const log = gl.getProgramInfoLog(p);
    gl.deleteProgram(p);
    throw new Error("program: " + log);
  }
  return p;
}

function uniforms(gl, prog, names) {
  const out = {};
  for (const n of names) out[n] = gl.getUniformLocation(prog, n);
  return out;
}

// mount(container, opts) → { dispose, load, fit, dims } | null (no WebGL).
// opts: { text, onStatus(msg), onDims(dims), onMeasures(list), fmtLen(mm) }.
// fmtLen formats a millimetre length for the overlay labels (the portal passes
// its Settings › Units formatter); without it the labels read millimetres.
function mount(container, opts) {
  opts = opts || {};
  const status = opts.onStatus || (() => {});
  const fmtLabel = (mm) => (typeof opts.fmtLen === "function" ? opts.fmtLen(mm) : fmtDim(mm) + " mm");
  const canvas = document.createElement("canvas");
  canvas.style.cssText = "position:absolute;inset:0;width:100%;height:100%;display:block;touch-action:none;outline:none";
  canvas.tabIndex = 0;
  canvas.setAttribute("role", "img");
  canvas.setAttribute("aria-label", "3D model — drag to rotate, scroll to zoom");
  const gl = canvas.getContext("webgl", { antialias: true, alpha: true }) ||
    canvas.getContext("experimental-webgl", { antialias: true, alpha: true });
  if (!gl) return null;

  // ── DOM scaffolding: labels, toolbar, hint ──
  const labels = document.createElement("div");
  labels.className = "mv-labels";
  const bar = document.createElement("div");
  bar.className = "mv-bar";
  const hint = document.createElement("div");
  hint.className = "mv-hint";
  const wrap = document.createElement("div");
  wrap.className = "mv-root";
  wrap.appendChild(canvas);
  wrap.appendChild(labels);
  wrap.appendChild(bar);
  wrap.appendChild(hint);
  container.appendChild(wrap);

  const css = getComputedStyle(document.documentElement);
  const col = {
    line: cssColor(css.getPropertyValue("--line"), [42, 54, 72, 1]),
    acc: cssColor(css.getPropertyValue("--acc"), [90, 169, 255, 1]),
  };
  const meshColor = [0.62, 0.66, 0.72]; // neutral CAD grey-blue, shaded by the lights
  const boxColor = [col.line[0] / 255, col.line[1] / 255, col.line[2] / 255, 0.9];
  const measColor = [col.acc[0] / 255, col.acc[1] / 255, col.acc[2] / 255, 1];
  const axisColors = [
    [0.88, 0.36, 0.36, 1], // X
    [0.36, 0.72, 0.44, 1], // Y
    [0.36, 0.56, 0.92, 1], // Z
  ];

  // ── state ──
  let mesh = null; // { positions, normals, bbox, triangles, vertices }
  let upAxis = "z";
  let showBox = true;
  let measureMode = false;
  let pending = null; // first point of a measurement in progress
  const measures = []; // { a, b, dist }
  const cam = {
    dir: v3.norm([1, -1, 1]), // target → eye
    up: [0, 0, 1],
    target: [0, 0, 0],
    dist: 10,
    radius: 1,
  };
  let disposed = false;
  let raf = 0;

  // ── GL resources ──
  let progMesh, progLine, progPoint;
  let bufPos, bufNrm, bufBox, bufSeg, bufPts, bufGiz;
  let locMesh, locLine, locPoint;
  try {
    progMesh = program(gl, MESH_VS, MESH_FS);
    progLine = program(gl, LINE_VS, LINE_FS);
    progPoint = program(gl, POINT_VS, POINT_FS);
    locMesh = {
      proj: gl.getUniformLocation(progMesh, "uProj"),
      view: gl.getUniformLocation(progMesh, "uView"),
      key: gl.getUniformLocation(progMesh, "uKey"),
      fill: gl.getUniformLocation(progMesh, "uFill"),
      color: gl.getUniformLocation(progMesh, "uColor"),
      pos: gl.getAttribLocation(progMesh, "aPos"),
      nrm: gl.getAttribLocation(progMesh, "aNormal"),
    };
    locLine = {
      proj: gl.getUniformLocation(progLine, "uProj"),
      view: gl.getUniformLocation(progLine, "uView"),
      color: gl.getUniformLocation(progLine, "uColor"),
      pos: gl.getAttribLocation(progLine, "aPos"),
    };
    locPoint = {
      proj: gl.getUniformLocation(progPoint, "uProj"),
      view: gl.getUniformLocation(progPoint, "uView"),
      color: gl.getUniformLocation(progPoint, "uColor"),
      pos: gl.getAttribLocation(progPoint, "aPos"),
    };
  } catch (e) {
    wrap.remove();
    status("The 3D viewer could not start: " + e.message);
    return null;
  }
  bufPos = gl.createBuffer();
  bufNrm = gl.createBuffer();
  bufBox = gl.createBuffer();
  bufSeg = gl.createBuffer();
  bufPts = gl.createBuffer();
  bufGiz = gl.createBuffer();

  // ── toolbar ──
  const mkBtn = (text, title, onClick) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "mv-btn";
    b.textContent = text;
    if (title) b.title = title;
    b.addEventListener("click", ev => { ev.stopPropagation(); onClick(b); });
    bar.appendChild(b);
    return b;
  };
  mkBtn("Fit", "Fit the model to the view", () => fit(true));
  mkBtn("Front", "Front view", () => setView("front"));
  mkBtn("Top", "Top view", () => setView("top"));
  mkBtn("Right", "Right view", () => setView("right"));
  mkBtn("Iso", "Isometric view", () => setView("iso"));
  const boxBtn = mkBtn("Box", "Show or hide the bounding box", () => {
    showBox = !showBox;
    boxBtn.classList.toggle("on", showBox);
  });
  boxBtn.classList.add("on");
  const measBtn = mkBtn("Measure", "Measure point-to-point distances", () => {
    measureMode = !measureMode;
    measBtn.classList.toggle("on", measureMode);
    pending = null;
    updateHint();
  });
  mkBtn("Clear", "Clear the measurements", () => {
    measures.length = 0;
    pending = null;
    emitMeasures();
    updateHint();
  });
  const upBtn = mkBtn("Up: Z", "Switch the up axis between Z (CAD) and Y", () => {
    upAxis = upAxis === "z" ? "y" : "z";
    upBtn.textContent = "Up: " + upAxis.toUpperCase();
    cam.up = standardViews(upAxis).iso.up.slice();
  });

  function updateHint() {
    hint.textContent = measureMode
      ? (pending ? "Click the second point." : "Click two points on the model to measure. Esc cancels.")
      : "Drag to rotate · right-drag or Shift-drag to pan · scroll to zoom";
  }

  // ── labels ──
  const dimLabels = [0, 1, 2].map(() => {
    const el = document.createElement("div");
    el.className = "mv-dim";
    labels.appendChild(el);
    return el;
  });
  const measLabels = [];
  const gizmoLabels = ["X", "Y", "Z"].map(t => {
    const el = document.createElement("div");
    el.className = "mv-axis";
    el.textContent = t;
    labels.appendChild(el);
    return el;
  });
  function measLabel() {
    if (!measLabels.length) {
      const el = document.createElement("div");
      el.className = "mv-dim mv-meas";
      labels.appendChild(el);
      measLabels.push(el);
    } else {
      const el = measLabels[0];
      const copy = el.cloneNode(false);
      labels.appendChild(copy);
      measLabels.push(copy);
    }
    return measLabels[measLabels.length - 1];
  }

  function emitDims() {
    if (!mesh || !opts.onDims) return;
    opts.onDims({
      extents: mesh.bbox.extents.slice(),
      bbox: { min: mesh.bbox.min.slice(), max: mesh.bbox.max.slice() },
      triangles: mesh.triangles,
      vertices: mesh.vertices,
      unit: "mm",
    });
  }
  function emitMeasures() {
    if (opts.onMeasures) opts.onMeasures(measures.map(m => ({ a: m.a, b: m.b, dist: m.dist })));
  }

  // ── camera ──
  function eyePos() {
    return v3.add(cam.target, v3.scale(cam.dir, cam.dist));
  }
  function cameraBasis() {
    const eye = eyePos();
    const forward = v3.norm(v3.sub(cam.target, eye));
    const right = v3.norm(v3.cross(forward, upHintFor(forward, cam.up)));
    const up = v3.norm(v3.cross(right, forward));
    return { eye, forward, right, up };
  }
  function fit(keepView) {
    if (!mesh) return;
    const b = mesh.bbox;
    cam.target = [(b.min[0] + b.max[0]) / 2, (b.min[1] + b.max[1]) / 2, (b.min[2] + b.max[2]) / 2];
    const dx = b.extents[0], dy = b.extents[1], dz = b.extents[2];
    cam.radius = 0.5 * Math.sqrt(dx * dx + dy * dy + dz * dz) || 1;
    cam.dist = (cam.radius / Math.sin(FOV / 2)) * 1.08;
    if (!keepView) {
      const v = standardViews(upAxis).iso;
      cam.dir = v.dir.slice();
      cam.up = v.up.slice();
    }
  }
  function setView(name) {
    const v = standardViews(upAxis)[name];
    if (!v) return;
    cam.dir = v.dir.slice();
    cam.up = v.up.slice();
  }
  function clampDist(d) {
    return Math.min(cam.radius * 40, Math.max(cam.radius * 0.02, d));
  }

  // ── load the mesh ──
  function load(text) {
    let parsed;
    try {
      parsed = parseOBJ(text);
    } catch (e) {
      status("The model could not be read: " + e.message);
      return;
    }
    if (!parsed) {
      status("The model holds no triangles.");
      return;
    }
    const box = meshBBox(parsed.positions);
    mesh = {
      positions: parsed.positions,
      normals: parsed.normals || flatNormals(parsed.positions),
      bbox: box,
      triangles: parsed.triangles,
      vertices: parsed.vertices,
    };
    gl.bindBuffer(gl.ARRAY_BUFFER, bufPos);
    gl.bufferData(gl.ARRAY_BUFFER, mesh.positions, gl.STATIC_DRAW);
    gl.bindBuffer(gl.ARRAY_BUFFER, bufNrm);
    gl.bufferData(gl.ARRAY_BUFFER, mesh.normals, gl.STATIC_DRAW);
    gl.bindBuffer(gl.ARRAY_BUFFER, bufBox);
    const edges = [];
    for (const pair of bboxEdges(box)) edges.push(pair[0], pair[1]);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(edges.flat()), gl.STATIC_DRAW);
    fit(false);
    updateHint();
    emitDims();
    status("");
  }

  // ── drawing ──
  function resize() {
    if (disposed) return null;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const r = container.getBoundingClientRect();
    const w = Math.max(1, Math.round(r.width * dpr));
    const h = Math.max(1, Math.round(r.height * dpr));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
    return r;
  }

  function drawLines(proj, view, segments, color) {
    if (!segments.length) return;
    gl.useProgram(progLine);
    gl.uniformMatrix4fv(locLine.proj, false, proj);
    gl.uniformMatrix4fv(locLine.view, false, view);
    gl.uniform4fv(locLine.color, color);
    gl.enableVertexAttribArray(locLine.pos);
    gl.bindBuffer(gl.ARRAY_BUFFER, bufSeg);
    const flat = [];
    for (const s of segments) flat.push(s[0], s[1], s[2]);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(flat), gl.DYNAMIC_DRAW);
    gl.vertexAttribPointer(locLine.pos, 3, gl.FLOAT, false, 0, 0);
    gl.drawArrays(gl.LINES, 0, segments.length);
  }

  function draw() {
    if (disposed) return;
    raf = requestAnimationFrame(draw);
    // The host may have removed the container without disposing (a tab switch):
    // let go of the GL context instead of spinning on a detached canvas.
    if (!canvas.isConnected) { dispose(); return; }
    const rect = resize();
    if (!rect || rect.width < 2 || rect.height < 2) return;
    const dpr = canvas.width / rect.width;
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    if (!mesh) return;

    const { eye, forward, right, up } = cameraBasis();
    const aspect = rect.width / rect.height;
    const near = Math.max(cam.dist * 0.01, cam.radius * 0.005);
    const far = cam.dist + cam.radius * 4 + 1;
    const proj = mat4Perspective(FOV, aspect, near, far);
    const view = mat4LookAt(eye, cam.target, up);
    const projView = mat4Mul(proj, view);

    gl.enable(gl.DEPTH_TEST);
    // The mesh: a key light above the camera's shoulder and a weak fill from
    // below, so the shading reads at any angle. Two-sided: exports vary in
    // winding, and the fragment shader flips the normal for back faces.
    gl.useProgram(progMesh);
    const keyDir = v3.norm(v3.add(cam.dir, v3.scale(up, 0.55)));
    const fillDir = v3.norm(v3.add(cam.dir, v3.add(v3.scale(up, -0.5), v3.scale(right, -0.35))));
    gl.uniformMatrix4fv(locMesh.proj, false, proj);
    gl.uniformMatrix4fv(locMesh.view, false, view);
    gl.uniform3fv(locMesh.key, keyDir);
    gl.uniform3fv(locMesh.fill, fillDir);
    gl.uniform3fv(locMesh.color, meshColor);
    gl.enableVertexAttribArray(locMesh.pos);
    gl.bindBuffer(gl.ARRAY_BUFFER, bufPos);
    gl.vertexAttribPointer(locMesh.pos, 3, gl.FLOAT, false, 0, 0);
    gl.enableVertexAttribArray(locMesh.nrm);
    gl.bindBuffer(gl.ARRAY_BUFFER, bufNrm);
    gl.vertexAttribPointer(locMesh.nrm, 3, gl.FLOAT, false, 0, 0);
    gl.disable(gl.CULL_FACE);
    gl.drawArrays(gl.TRIANGLES, 0, mesh.positions.length / 3);

    // The bounding box (its edges were uploaded once, at load).
    if (showBox) {
      gl.useProgram(progLine);
      gl.uniformMatrix4fv(locLine.proj, false, proj);
      gl.uniformMatrix4fv(locLine.view, false, view);
      gl.uniform4fv(locLine.color, boxColor);
      gl.enableVertexAttribArray(locLine.pos);
      gl.bindBuffer(gl.ARRAY_BUFFER, bufBox);
      gl.vertexAttribPointer(locLine.pos, 3, gl.FLOAT, false, 0, 0);
      gl.drawArrays(gl.LINES, 0, 24);
    }

    // Measurement segments and endpoints.
    const segs = [];
    for (const m of measures) segs.push([m.a, m.b]);
    if (segs.length) drawLines(proj, view, segs, measColor);
    const pts = [];
    for (const m of measures) pts.push(m.a, m.b);
    if (pending) pts.push(pending);
    if (pts.length) {
      gl.useProgram(progPoint);
      gl.uniformMatrix4fv(locPoint.proj, false, proj);
      gl.uniformMatrix4fv(locPoint.view, false, view);
      gl.uniform4fv(locPoint.color, measColor);
      gl.enableVertexAttribArray(locPoint.pos);
      gl.bindBuffer(gl.ARRAY_BUFFER, bufPts);
      const flat = [];
      for (const p of pts) flat.push(p[0], p[1], p[2]);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(flat), gl.DYNAMIC_DRAW);
      gl.vertexAttribPointer(locPoint.pos, 3, gl.FLOAT, false, 0, 0);
      gl.drawArrays(gl.POINTS, 0, pts.length);
    }

    // The gizmo: the line program in a corner viewport, rotation only, so the
    // axes always show which way the model points. The viewport moves with the
    // scissor, or the ortho projection would map into the whole canvas.
    const gs = Math.min(84, Math.max(56, rect.width * 0.14)) * dpr;
    const gx = canvas.width - gs - 10 * dpr;
    const gy = 10 * dpr;
    gl.enable(gl.SCISSOR_TEST);
    gl.scissor(gx, gy, gs, gs);
    gl.viewport(gx, gy, gs, gs);
    gl.clear(gl.DEPTH_BUFFER_BIT);
    const gizView = mat4ViewRot(v3.scale(cam.dir, -1), cam.up);
    const gizProj = mat4Ortho(-1.5, 1.5, -1.5, 1.5, -4, 4);
    const gizPV = mat4Mul(gizProj, gizView);
    const gizRect = { x: gx / dpr, y: rect.height - (gy + gs) / dpr, w: gs / dpr, h: gs / dpr };
    gl.useProgram(progLine);
    gl.enableVertexAttribArray(locLine.pos);
    for (let i = 0; i < 3; i++) {
      const axis = [0, 0, 0];
      axis[i] = 1;
      gl.uniformMatrix4fv(locLine.proj, false, gizProj);
      gl.uniformMatrix4fv(locLine.view, false, gizView);
      gl.uniform4fv(locLine.color, axisColors[i]);
      gl.bindBuffer(gl.ARRAY_BUFFER, bufGiz);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([0, 0, 0, axis[0], axis[1], axis[2]]), gl.DYNAMIC_DRAW);
      gl.vertexAttribPointer(locLine.pos, 3, gl.FLOAT, false, 0, 0);
      gl.drawArrays(gl.LINES, 0, 2);
      const tip = projectPoint(axis, gizPV, gizRect);
      const el = gizmoLabels[i];
      if (tip) {
        el.style.display = "";
        el.style.transform = "translate(" + (tip[0] - 5) + "px," + (tip[1] - 8) + "px)";
        el.style.color = "rgb(" + axisColors[i].slice(0, 3).map(c => Math.round(c * 255)).join(",") + ")";
      } else {
        el.style.display = "none";
      }
    }
    gl.disable(gl.SCISSOR_TEST);

    // Dimension labels at the midpoints of the three bottom edges.
    const b = mesh.bbox;
    const edgeMids = [
      [(b.min[0] + b.max[0]) / 2, b.min[1], b.min[2]],
      [b.max[0], (b.min[1] + b.max[1]) / 2, b.min[2]],
      [b.max[0], b.max[1], (b.min[2] + b.max[2]) / 2],
    ];
    const screen = { x: 0, y: 0, w: rect.width, h: rect.height };
    for (let i = 0; i < 3; i++) {
      const el = dimLabels[i];
      if (!showBox) { el.style.display = "none"; continue; }
      const p = projectPoint(edgeMids[i], projView, screen);
      if (!p) { el.style.display = "none"; continue; }
      el.style.display = "";
      el.textContent = fmtLabel(b.extents[i]);
      el.style.transform = "translate(" + (p[0] - 26) + "px," + (p[1] - 10) + "px)";
    }
    // Keep the measurement labels in step with the list (one per measurement).
    while (measLabels.length < measures.length) measLabel();
    for (let i = 0; i < measLabels.length; i++) {
      const el = measLabels[i];
      const m = measures[i];
      if (!m) { el.style.display = "none"; continue; }
      const mid = [(m.a[0] + m.b[0]) / 2, (m.a[1] + m.b[1]) / 2, (m.a[2] + m.b[2]) / 2];
      const p = projectPoint(mid, projView, screen);
      if (!p) { el.style.display = "none"; continue; }
      el.style.display = "";
      el.textContent = fmtLabel(m.dist);
      el.style.transform = "translate(" + (p[0] - 26) + "px," + (p[1] - 24) + "px)";
    }
  }

  // ── pointer controls ──
  const pointers = new Map();
  let drag = null; // { mode: "orbit" | "pan", x, y, moved, t }
  let pinch = null; // { dist, cx, cy }

  function onPointerDown(ev) {
    if (disposed) return;
    try { canvas.setPointerCapture(ev.pointerId); } catch (e) { /* the capture is a convenience */ }
    pointers.set(ev.pointerId, [ev.clientX, ev.clientY]);
    if (pointers.size === 2) {
      const [p1, p2] = [...pointers.values()];
      pinch = {
        dist: Math.hypot(p2[0] - p1[0], p2[1] - p1[1]) || 1,
        cx: (p1[0] + p2[0]) / 2,
        cy: (p1[1] + p2[1]) / 2,
      };
      drag = null;
      return;
    }
    const pan = ev.button === 2 || ev.button === 1 || ev.shiftKey;
    drag = { mode: pan ? "pan" : "orbit", x: ev.clientX, y: ev.clientY, moved: 0, t: performance.now() };
  }

  function panBy(dx, dy) {
    const { right, up } = cameraBasis();
    const r = container.getBoundingClientRect();
    const s = (2 * cam.dist * Math.tan(FOV / 2)) / Math.max(r.height, 1);
    // Grab style: the content follows the cursor.
    cam.target = v3.add(cam.target, v3.add(v3.scale(right, -dx * s), v3.scale(up, dy * s)));
  }

  function onPointerMove(ev) {
    if (disposed || !pointers.has(ev.pointerId)) return;
    pointers.set(ev.pointerId, [ev.clientX, ev.clientY]);
    if (pinch && pointers.size === 2) {
      const [p1, p2] = [...pointers.values()];
      const d = Math.hypot(p2[0] - p1[0], p2[1] - p1[1]) || 1;
      const cx = (p1[0] + p2[0]) / 2;
      const cy = (p1[1] + p2[1]) / 2;
      cam.dist = clampDist(cam.dist * (pinch.dist / d));
      panBy(cx - pinch.cx, cy - pinch.cy);
      pinch.dist = d;
      pinch.cx = cx;
      pinch.cy = cy;
      return;
    }
    if (!drag) return;
    const dx = ev.clientX - drag.x;
    const dy = ev.clientY - drag.y;
    drag.x = ev.clientX;
    drag.y = ev.clientY;
    drag.moved += Math.abs(dx) + Math.abs(dy);
    if (drag.mode === "pan") {
      panBy(dx, dy);
      return;
    }
    // Orbit, grab style: the surface under the cursor follows the cursor.
    const worldUp = upAxis === "y" ? [0, 1, 0] : [0, 0, 1];
    cam.dir = v3.norm(v3.rot(cam.dir, worldUp, -dx * 0.005));
    const { right } = cameraBasis();
    cam.dir = v3.norm(v3.rot(cam.dir, right, -dy * 0.005));
    // Keep the eye off the up pole, where the basis degenerates.
    const along = v3.dot(cam.dir, v3.norm(worldUp));
    if (Math.abs(along) > 0.9995) {
      cam.dir = v3.norm(v3.add(cam.dir, v3.scale(worldUp, along >= 0 ? -0.002 : 0.002)));
    }
  }

  function onPointerUp(ev) {
    pointers.delete(ev.pointerId);
    if (pointers.size < 2) pinch = null;
    if (!drag) return;
    const wasClick = drag.moved < 5 && performance.now() - drag.t < 400 && ev.button === 0;
    drag = null;
    if (!wasClick || !measureMode || !mesh) return;
    // A click in measure mode: pick the nearest surface point.
    const r = container.getBoundingClientRect();
    const px = ev.clientX - r.left;
    const py = ev.clientY - r.top;
    const { eye, forward, right, up } = cameraBasis();
    const nx = (px / r.width) * 2 - 1;
    const ny = 1 - (py / r.height) * 2;
    const tanHalf = Math.tan(FOV / 2);
    const dir = v3.norm(v3.add(forward, v3.add(
      v3.scale(right, nx * tanHalf * (r.width / r.height)),
      v3.scale(up, ny * tanHalf),
    )));
    const hit = pickTriangle(mesh.positions, eye, dir);
    if (!hit) return;
    if (!pending) {
      pending = hit.point;
    } else {
      measures.push({ a: pending, b: hit.point, dist: v3.len(v3.sub(pending, hit.point)) });
      pending = null;
      emitMeasures();
    }
    updateHint();
  }

  function onWheel(ev) {
    if (disposed) return;
    ev.preventDefault();
    cam.dist = clampDist(cam.dist * Math.exp(ev.deltaY * 0.0012));
  }

  function onKey(ev) {
    if (ev.key !== "Escape" || !measureMode) return;
    if (pending) {
      pending = null;
      updateHint();
    } else {
      measureMode = false;
      measBtn.classList.remove("on");
      updateHint();
    }
  }

  function onContext(ev) { ev.preventDefault(); }

  canvas.addEventListener("pointerdown", onPointerDown);
  canvas.addEventListener("pointermove", onPointerMove);
  canvas.addEventListener("pointerup", onPointerUp);
  canvas.addEventListener("pointercancel", onPointerUp);
  canvas.addEventListener("wheel", onWheel, { passive: false });
  canvas.addEventListener("contextmenu", onContext);
  canvas.addEventListener("keydown", onKey);
  const ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(() => resize()) : null;
  if (ro) ro.observe(container);

  // ── go ──
  updateHint();
  if (opts.text != null) load(opts.text);
  raf = requestAnimationFrame(draw);

  function dispose() {
    if (disposed) return;
    disposed = true;
    cancelAnimationFrame(raf);
    if (ro) ro.disconnect();
    canvas.removeEventListener("pointerdown", onPointerDown);
    canvas.removeEventListener("pointermove", onPointerMove);
    canvas.removeEventListener("pointerup", onPointerUp);
    canvas.removeEventListener("pointercancel", onPointerUp);
    canvas.removeEventListener("wheel", onWheel);
    canvas.removeEventListener("contextmenu", onContext);
    canvas.removeEventListener("keydown", onKey);
    for (const buf of [bufPos, bufNrm, bufBox, bufSeg, bufPts, bufGiz]) {
      if (buf) gl.deleteBuffer(buf);
    }
    for (const p of [progMesh, progLine, progPoint]) {
      if (p) gl.deleteProgram(p);
    }
    const ext = gl.getExtension("WEBGL_lose_context");
    if (ext) ext.loseContext();
    wrap.remove();
  }

  return {
    dispose,
    load,
    fit: () => fit(false),
    /** The mesh's bounding box and extents, once loaded. */
    dims: () => (mesh ? { extents: mesh.bbox.extents.slice(), bbox: mesh.bbox } : null),
  };
}

const api = { mount, parseOBJ, meshBBox, flatNormals, bboxEdges, pickTriangle, fmtDim, projectPoint, standardViews, cssColor };
if (typeof window !== "undefined") window.PdmModelViewer = api;
if (typeof module !== "undefined" && module.exports) module.exports = api;

})();