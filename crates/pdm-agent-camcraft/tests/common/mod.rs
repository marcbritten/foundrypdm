//! Reading a posted OpenSBP program in the live sheet tests (2026-11-27).

#![allow(dead_code, clippy::unwrap_used)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Copies a posted program to `PDM_TEST_KEEP_DIR`, when it's set, to read after the run.
pub fn keep(program: &Path, name: &str) {
    if let Some(dir) = std::env::var_os("PDM_TEST_KEEP_DIR") {
        std::fs::copy(program, Path::new(&dir).join(name)).unwrap();
    }
}

/// The camcraft-cli named by `PDM_TEST_CAMCRAFT_CLI`, when it names a file. It names another
/// camcraft-cli, for example a build of CamCraft main. None when the variable is not set.
pub fn cli_path() -> Option<PathBuf> {
    std::env::var_os("PDM_TEST_CAMCRAFT_CLI").map(PathBuf::from).filter(|p| p.is_file())
}

/// The `cli` line of a `[[connector]]` table, from [`cli_path`]. Empty when there is no path.
pub fn cli_line() -> String {
    match cli_path() {
        Some(cli) => format!("cli = \"{}\"\n", cli.display().to_string().replace('\\', "/")),
        None => String::new(),
    }
}

/// What [`cutting_points`] reads: the points, the M3 moves as (dxy, dz) and the speeds (xy, z).
pub type Cutting = (Vec<[f64; 3]>, Vec<(f64, f64)>, Vec<(f64, f64)>);

/// The tool's positions on cutting moves below `top` (mm, Z from the bed), in the program's
/// sections (`' <name> - <kind>` comments) whose name starts with one of `sections`: M2/M3/MZ moves
/// and CG arc ends (J moves only move the tool). Also each of those sections' M3 moves as (dxy, dz),
/// and every `MS` speed line, in mm/s.
pub fn cutting_points(program: &str, top: f64, sections: &[&str]) -> Cutting {
    let (mut pos, mut pts, mut moves, mut speeds) = ([0.0f64; 3], Vec::new(), Vec::new(), Vec::new());
    let mut inside = false;
    for line in program.lines() {
        if let Some(c) = line.strip_prefix("' ") {
            if c.contains(" - ") {
                inside = sections.iter().any(|s| c.starts_with(s));
            }
            continue;
        }
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let num = |i: usize| f.get(i).and_then(|s| s.parse::<f64>().ok());
        let (cut, new) = match f[0] {
            "MS" => {
                if inside {
                    speeds.push((num(1).unwrap_or(0.0), num(2).unwrap_or(0.0)));
                }
                continue;
            }
            "J2" | "M2" => (f[0] == "M2", [num(1).unwrap_or(pos[0]), num(2).unwrap_or(pos[1]), pos[2]]),
            "J3" | "M3" => (f[0] == "M3", [num(1).unwrap_or(pos[0]), num(2).unwrap_or(pos[1]), num(3).unwrap_or(pos[2])]),
            "JZ" | "MZ" => (f[0] == "MZ", [pos[0], pos[1], num(1).unwrap_or(pos[2])]),
            "CG" => (true, [num(2).unwrap_or(pos[0]), num(3).unwrap_or(pos[1]), pos[2]]),
            _ => continue,
        };
        if inside && f[0] == "M3" {
            moves.push((((new[0] - pos[0]).powi(2) + (new[1] - pos[1]).powi(2)).sqrt(), new[2] - pos[2]));
        }
        if inside && cut && new[2] < top - 1e-6 {
            pts.push(new);
        }
        pos = new;
    }
    (pts, moves, speeds)
}

/// The parts' outer boxes in the program's coordinates. The features answer's contour centres are
/// CamCraft's job coordinates, the sheet's centre at 0,0 (whatever the key's name says); the work
/// zero is the sheet's corner at the most X and least Y, so
/// X = job X - length / 2 and Y = job Y + width / 2.
pub fn part_boxes(features: &Value, length: f64, width: f64) -> Vec<[f64; 4]> {
    features["chains"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["role"] == "outline")
        .map(|c| {
            let (cx, cy) = (c["centre_from_sheet_corner"][0].as_f64().unwrap(), c["centre_from_sheet_corner"][1].as_f64().unwrap());
            let (w, h) = (c["size"][0].as_f64().unwrap(), c["size"][1].as_f64().unwrap());
            let (x, y) = (cx - length / 2.0, cy + width / 2.0);
            [x - w / 2.0, y - h / 2.0, x + w / 2.0, y + h / 2.0]
        })
        .collect()
}

/// How far the farthest point is outside every box (0 inside one).
pub fn farthest_outside(points: &[[f64; 3]], boxes: &[[f64; 4]]) -> f64 {
    points
        .iter()
        .map(|p| boxes.iter().map(|b| ((b[0] - p[0]).max(0.0).max(p[0] - b[2])).hypot((b[1] - p[1]).max(0.0).max(p[1] - b[3]))).fold(f64::INFINITY, f64::min))
        .fold(0.0f64, f64::max)
}

/// The angles (degrees) of the M3 moves that go down while moving across: the ramps.
pub fn ramp_angles(moves: &[(f64, f64)]) -> Vec<f64> {
    moves.iter().filter(|(dxy, dz)| *dz < -0.1 && *dxy > 1.0).map(|(dxy, dz)| (-dz / dxy).atan().to_degrees()).collect()
}

/// The Z speed (mm/s, the `MS` line in force) of each straight plunge (straight down, with no move
/// across) by program section (`' <name> - <kind>`).
pub fn plunge_speeds(program: &str) -> BTreeMap<String, Vec<f64>> {
    let (mut pos, mut z_speed, mut sec) = ([0.0f64; 3], f64::NAN, String::new());
    let mut out: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for line in program.lines() {
        if let Some(c) = line.strip_prefix("' ") {
            if let Some((name, _)) = c.split_once(" - ") {
                sec = name.to_owned();
            }
            continue;
        }
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let num = |i: usize| f.get(i).and_then(|s| s.parse::<f64>().ok());
        let new = match f[0] {
            "MS" => {
                z_speed = num(2).unwrap_or(f64::NAN);
                continue;
            }
            "J2" | "M2" => [num(1).unwrap_or(pos[0]), num(2).unwrap_or(pos[1]), pos[2]],
            "J3" | "M3" => [num(1).unwrap_or(pos[0]), num(2).unwrap_or(pos[1]), num(3).unwrap_or(pos[2])],
            "JZ" | "MZ" => [pos[0], pos[1], num(1).unwrap_or(pos[2])],
            "CG" => [num(2).unwrap_or(pos[0]), num(3).unwrap_or(pos[1]), pos[2]],
            _ => continue,
        };
        let down = matches!(f[0], "M3" | "MZ") && new[2] < pos[2] - 0.05 && (new[0] - pos[0]).abs() < 1e-6 && (new[1] - pos[1]).abs() < 1e-6;
        if down {
            out.entry(sec.clone()).or_default().push(z_speed);
        }
        pos = new;
    }
    out
}
