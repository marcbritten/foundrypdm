//! The router layers of a flat: the outline on `OUTLINE`, each cut-out on `THROUGH` and each
//! pocket on `DEPTH_<mm>`, the depth from the up face to the pocket floor.

use super::dxf::Primitive;

/// A depth in mm as a layer writes it: at most 2 decimals, no trailing zeros ("6.35", "6", "12.5").
pub fn depth_text(mm: f64) -> String {
    let rounded = (mm * 100.0).round() / 100.0;
    // A value that rounds to zero is written as 0, never as -0.
    let rounded = if rounded == 0.0 { 0.0 } else { rounded };
    let text = format!("{rounded:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The two depths of a `POCKET_<side>_Z<z0>_TO_<z1>_MM` layer, with its side.
/// `None` when the layer does not have that shape.
fn pocket_span(layer: &str) -> Option<(&str, f64, f64)> {
    let body = layer.strip_prefix("POCKET_")?;
    let (side, span) = body.split_once("_Z")?;
    let (z0_text, rest) = span.split_once("_TO_")?;
    let z1_text = rest.strip_suffix("_MM")?;
    let z0: f64 = z0_text.parse().ok()?;
    let z1: f64 = z1_text.parse().ok()?;
    if z0.is_finite() && z1.is_finite() {
        Some((side, z0, z1))
    } else {
        None
    }
}

/// The router layer for one layer of a CLI flat.
///
/// - `CUT` gives `THROUGH`.
/// - `POCKET_TOP_Z<z0>_TO_<z1>_MM` gives `DEPTH_<z1 - z0>`.
/// - `POCKET_BOTTOM_...` is refused: the pocket opens from the face that is down on the router.
/// - A `POCKET_` layer that does not parse is refused, with its name.
/// - Every other layer (`OUTLINE` too) stays as it is.
pub fn router_layer(layer: &str) -> Result<String, String> {
    if layer == "CUT" {
        return Ok("THROUGH".to_string());
    }
    if !layer.starts_with("POCKET_") {
        return Ok(layer.to_string());
    }
    let refused = || format!("the pocket layer {layer} does not parse");
    let Some((side, z0, z1)) = pocket_span(layer) else {
        return Err(refused());
    };
    let depth = z1 - z0;
    if side == "BOTTOM" {
        return Err(format!(
            "a pocket opens from the face that is down on the router ({layer})"
        ));
    }
    if side != "TOP" || depth <= 0.0 {
        return Err(refused());
    }
    Ok(format!("DEPTH_{}", depth_text(depth)))
}

/// The same primitives on their router layers. The first refused layer gives its reason.
pub fn to_router_layers(prims: &[Primitive]) -> Result<Vec<Primitive>, String> {
    prims
        .iter()
        .map(|prim| {
            let mut out = prim.clone();
            let slot = match &mut out {
                Primitive::Line { layer, .. }
                | Primitive::Circle { layer, .. }
                | Primitive::Arc { layer, .. }
                | Primitive::Polyline { layer, .. }
                | Primitive::Point { layer, .. }
                | Primitive::Text { layer, .. } => layer,
            };
            *slot = router_layer(slot.as_str())?;
            Ok(out)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::geom::Point;
    use super::*;

    fn line(layer: &str) -> Primitive {
        Primitive::Line {
            layer: layer.to_string(),
            start: Point { x: 0.0, y: 0.0 },
            end: Point { x: 10.0, y: 0.0 },
        }
    }

    fn arc(layer: &str) -> Primitive {
        Primitive::Arc {
            layer: layer.to_string(),
            center: Point { x: 1.0, y: 2.0 },
            radius: 3.0,
            start_deg: 0.0,
            end_deg: 90.0,
        }
    }

    #[test]
    fn cut_becomes_through() {
        assert_eq!(router_layer("CUT"), Ok("THROUGH".to_string()));
    }

    #[test]
    fn outline_stays() {
        assert_eq!(router_layer("OUTLINE"), Ok("OUTLINE".to_string()));
    }

    #[test]
    fn a_top_pocket_gives_its_depth() {
        assert_eq!(
            router_layer("POCKET_TOP_Z12.650000_TO_19.000000_MM"),
            Ok("DEPTH_6.35".to_string())
        );
        assert_eq!(router_layer("POCKET_TOP_Z0.000000_TO_6.000000_MM"), Ok("DEPTH_6".to_string()));
        assert_eq!(
            router_layer("POCKET_TOP_Z1.000000_TO_13.500000_MM"),
            Ok("DEPTH_12.5".to_string())
        );
    }

    #[test]
    fn a_bottom_pocket_is_refused() {
        assert_eq!(
            router_layer("POCKET_BOTTOM_Z0.000000_TO_6.350000_MM"),
            Err("a pocket opens from the face that is down on the router (POCKET_BOTTOM_Z0.000000_TO_6.350000_MM)".to_string())
        );
    }

    #[test]
    fn a_pocket_layer_that_does_not_parse_is_refused() {
        assert_eq!(
            router_layer("POCKET_TOP_ZX_TO_1_MM"),
            Err("the pocket layer POCKET_TOP_ZX_TO_1_MM does not parse".to_string())
        );
    }

    #[test]
    fn depth_text_rounds_and_trims() {
        assert_eq!(depth_text(6.3499999), "6.35");
        assert_eq!(depth_text(6.0), "6");
        assert_eq!(depth_text(12.5), "12.5");
        assert_eq!(depth_text(-0.001), "0");
    }

    #[test]
    fn to_router_layers_changes_only_the_layer() {
        let prims = vec![line("CUT"), arc("POCKET_TOP_Z0.000000_TO_6.000000_MM")];
        let out = to_router_layers(&prims);
        assert_eq!(
            out,
            Ok(vec![
                Primitive::Line {
                    layer: "THROUGH".to_string(),
                    start: Point { x: 0.0, y: 0.0 },
                    end: Point { x: 10.0, y: 0.0 },
                },
                Primitive::Arc {
                    layer: "DEPTH_6".to_string(),
                    center: Point { x: 1.0, y: 2.0 },
                    radius: 3.0,
                    start_deg: 0.0,
                    end_deg: 90.0,
                },
            ])
        );
    }
}
