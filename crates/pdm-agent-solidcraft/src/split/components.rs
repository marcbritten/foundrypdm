//! The components of a SolidCraft design: what `component.list`, `component.metadata` and
//! `assembly.bom` say about the bodies, and the rules that follow from it.
//!
//! The functions are pure. The split flow reads the CLI answers into these types, then asks the
//! rules. A design with no components gives no rows and no owners, so the flow keeps its old
//! results for it.

use std::collections::HashMap;

use serde_json::Value;

/// The id of the root component. It holds the bodies that are in no component.
pub const ROOT: i64 = 0;

/// One component of the design, from `component.list`.
#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    pub id: i64,
    pub name: String,
    /// The id of the parent component. None for the root.
    pub parent: Option<i64>,
    /// The body definitions that the component holds.
    pub bodies: Vec<String>,
    /// The placed copies of the component.
    pub occurrences: Vec<Occurrence>,
}

/// One placed copy of a component, from `component.list`.
#[derive(Debug, Clone, PartialEq)]
pub struct Occurrence {
    /// The occurrence name, such as `Normal:2`.
    pub name: String,
    /// The bom type that this occurrence has on its own, if it has one.
    pub bom_type: Option<String>,
}

/// The data of one component, from `component.metadata`. Empty text is None.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Metadata {
    pub bom_type: Option<String>,
    pub part_number: Option<String>,
    /// The static material of the component, if one is set.
    pub material: Option<String>,
}

/// One row of `assembly.bom`, grouped by definition.
#[derive(Debug, Clone, PartialEq)]
pub struct BomRow {
    pub bom_type: String,
    /// The component ids of the row. The first id is the component that the row counts.
    pub components: Vec<i64>,
    /// The number of placements, through subassemblies.
    pub count: u64,
    /// The total for all placements and its unit. None when the component has no bom quantity.
    pub quantity: Option<(f64, String)>,
}

/// The components of a `component.list` answer.
pub fn parse_components(answer: &Value) -> Result<Vec<Component>, String> {
    let list = answer
        .get("components")
        .and_then(Value::as_array)
        .ok_or_else(|| "it gave no component list".to_string())?;
    list.iter().map(parse_component).collect()
}

fn parse_component(entry: &Value) -> Result<Component, String> {
    let id = entry
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "a component had no id".to_string())?;
    let name = text_of(entry, "name").unwrap_or_default();
    let parent = entry.get("parent").and_then(Value::as_i64);
    let bodies = entry
        .get("bodies")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let occurrences = entry
        .get("occurrences")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_occurrence).collect())
        .unwrap_or_default();
    Ok(Component {
        id,
        name,
        parent,
        bodies,
        occurrences,
    })
}

fn parse_occurrence(entry: &Value) -> Option<Occurrence> {
    let name = entry.get("name").and_then(Value::as_str)?.to_string();
    Some(Occurrence {
        name,
        bom_type: non_empty(text_of(entry, "bom_type")),
    })
}

/// The component id and the data of a `component.metadata` answer.
pub fn parse_metadata(answer: &Value) -> Result<(i64, Metadata), String> {
    let id = answer
        .get("component")
        .and_then(Value::as_i64)
        .ok_or_else(|| "a component metadata answer had no component id".to_string())?;
    let metadata = Metadata {
        bom_type: non_empty(text_of(answer, "bom_type")),
        part_number: non_empty(text_of(answer, "part_number")),
        material: non_empty(text_of(answer, "material")),
    };
    Ok((id, metadata))
}

/// The rows of an `assembly.bom` answer.
pub fn parse_bom(answer: &Value) -> Result<Vec<BomRow>, String> {
    let rows = answer
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| "it gave no bill of materials rows".to_string())?;
    rows.iter().map(parse_row).collect()
}

fn parse_row(entry: &Value) -> Result<BomRow, String> {
    let bom_type = text_of(entry, "bom_type").unwrap_or_else(|| "normal".to_string());
    let components: Vec<i64> = entry
        .get("components")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let count = entry.get("count").and_then(Value::as_u64).unwrap_or(0);
    let quantity = entry.get("quantity").and_then(Value::as_f64).map(|q| {
        let unit = text_of(entry, "quantity_unit").unwrap_or_default();
        (q, unit)
    });
    Ok(BomRow {
        bom_type,
        components,
        count,
        quantity,
    })
}

/// The material of each body name in an `inspect.measure` answer (`{"bodies": [...]}`). A body
/// with no material is left out.
pub fn parse_materials(answer: &Value) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let bodies = answer.get("bodies").and_then(Value::as_array);
    for body in bodies.into_iter().flatten() {
        if let (Some(name), Some(material)) =
            (text_of(body, "name"), non_empty(text_of(body, "material")))
        {
            found.insert(name, material);
        }
    }
    found
}

/// The bodies of a `names_only` answer: each body name with its definition. A body with no
/// definition is its own definition.
pub fn parse_body_list(answer: &Value) -> Result<Vec<(String, String)>, String> {
    let bodies = answer
        .get("bodies")
        .and_then(Value::as_array)
        .ok_or_else(|| "it gave no body list".to_string())?;
    Ok(bodies.iter().filter_map(body_name_and_definition).collect())
}

/// The name and the definition of one body entry: a string, or an object with a string `name`
/// and an optional string `definition`.
pub fn body_name_and_definition(entry: &Value) -> Option<(String, String)> {
    if let Some(name) = entry.as_str() {
        return Some((name.to_string(), name.to_string()));
    }
    let name = entry.get("name").and_then(Value::as_str)?.to_string();
    let definition = entry
        .get("definition")
        .and_then(Value::as_str)
        .map_or_else(|| name.clone(), str::to_string);
    Some((name, definition))
}

fn text_of(entry: &Value, key: &str) -> Option<String> {
    entry.get(key).and_then(Value::as_str).map(str::to_string)
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty())
}

/// Whether a bom type leaves a component out of the cut parts.
pub fn is_left_out_type(bom_type: &str) -> bool {
    matches!(bom_type, "purchased" | "reference")
}

/// Whether a bom type makes cut parts.
pub fn is_cut_type(bom_type: &str) -> bool {
    matches!(bom_type, "normal" | "phantom" | "inseparable")
}

/// The note reason of a left-out component or placement, from its bom type. None for other types.
fn left_out_text(bom_type: &str, placed: bool) -> Option<&'static str> {
    match (bom_type, placed) {
        ("purchased", false) => Some("purchased part"),
        ("reference", false) => Some("reference part"),
        ("purchased", true) => Some("purchased placement"),
        ("reference", true) => Some("reference placement"),
        _ => None,
    }
}

/// Why the component `id` is left out: its own bom type, or that of a parent, is purchased or
/// reference. The walk starts at the component and goes up to the root. None when it is not left
/// out.
pub fn left_out_reason(
    id: i64,
    components: &[Component],
    metadata: &HashMap<i64, Metadata>,
) -> Option<&'static str> {
    let mut current = Some(id);
    let mut steps = 0;
    while let Some(c) = current {
        if c == ROOT || steps > components.len() {
            break;
        }
        steps += 1;
        let bom_type = metadata.get(&c).and_then(|m| m.bom_type.as_deref());
        if let Some(reason) = bom_type.and_then(|t| left_out_text(t, false)) {
            return Some(reason);
        }
        current = components.iter().find(|x| x.id == c).and_then(|x| x.parent);
    }
    None
}

/// The non-root component that holds the body definition `definition`, if any.
pub fn owner_of(definition: &str, components: &[Component]) -> Option<i64> {
    components
        .iter()
        .filter(|c| c.id != ROOT)
        .find(|c| c.bodies.iter().any(|b| b == definition))
        .map(|c| c.id)
}

/// The occurrence names on the path of a placed body name. The path is what follows
/// `<definition> (` up to the final `)`, split at `/`. `LeafBody (Sub:2/Leaf:1)` with the
/// definition `LeafBody` gives `Sub:2` and `Leaf:1`. A name that does not start with
/// `<definition> (`, or does not end with `)`, has no path, and gives an empty list.
pub fn occurrence_path(body_name: &str, definition: &str) -> Vec<String> {
    let prefix = format!("{definition} (");
    let inner = body_name
        .strip_prefix(prefix.as_str())
        .and_then(|rest| rest.strip_suffix(')'));
    match inner {
        Some(path) => path.split('/').map(str::to_string).collect(),
        None => Vec::new(),
    }
}

/// The components on the owner chain of `owner`, from the root down. The root is not in the chain.
pub fn owner_chain(owner: i64, components: &[Component]) -> Vec<&Component> {
    let mut chain: Vec<&Component> = Vec::new();
    let mut current = Some(owner);
    while let Some(id) = current {
        if id == ROOT || chain.len() > components.len() {
            break;
        }
        let Some(component) = components.iter().find(|c| c.id == id) else {
            break;
        };
        chain.push(component);
        current = component.parent;
    }
    chain.reverse();
    chain
}

/// The occurrence path of a body with the bare definition name: from the root down, the first
/// occurrence of each component on the chain. Empty when a component on the chain has no
/// occurrence.
pub fn bare_path(chain: &[&Component]) -> Vec<String> {
    let names: Option<Vec<String>> = chain
        .iter()
        .map(|c| c.occurrences.first().map(|o| o.name.clone()))
        .collect();
    names.unwrap_or_default()
}

/// Why a body is left out by its path. Element `k` of the path is an occurrence of the `k`th
/// component of `chain` (from the root down). None when no such occurrence is purchased or
/// reference.
pub fn placement_left_out(path: &[String], chain: &[&Component]) -> Option<&'static str> {
    for (name, component) in path.iter().zip(chain.iter()) {
        let found = component.occurrences.iter().find(|o| &o.name == name);
        if let Some(reason) = found
            .and_then(|o| o.bom_type.as_deref())
            .and_then(|t| left_out_text(t, true))
        {
            return Some(reason);
        }
    }
    None
}

/// The rows that count the component `id`: those whose first component is `id`.
pub fn rows_of(id: i64, rows: &[BomRow]) -> Vec<&BomRow> {
    rows.iter()
        .filter(|r| r.components.first() == Some(&id))
        .collect()
}

/// The units that count as a length. A row with one of them counts its placements, and its
/// quantity is not used.
fn is_length_unit(unit: &str) -> bool {
    matches!(
        unit.to_ascii_lowercase().as_str(),
        "mm" | "cm"
            | "m"
            | "in"
            | "inch"
            | "inches"
            | "ft"
            | "foot"
            | "feet"
            | "yd"
            | "yard"
            | "yards"
    )
}

/// The cut count of rows, and whether a row had a length unit.
///
/// A row of a cut type adds its quantity when its unit is "pieces". A row with a length unit adds
/// its count and sets the length flag. Any other row adds its count.
pub fn cut_count(rows: &[&BomRow]) -> (u64, bool) {
    let mut total: u64 = 0;
    let mut length = false;
    for row in rows.iter().filter(|r| is_cut_type(&r.bom_type)) {
        let amount = match &row.quantity {
            Some((quantity, unit)) if unit.eq_ignore_ascii_case("pieces") => quantity.round().max(0.0) as u64,
            Some((_, unit)) if is_length_unit(unit) => {
                length = true;
                row.count
            }
            _ => row.count,
        };
        total = total.saturating_add(amount);
    }
    (total, length)
}

/// The value that all `values` share, when every one is Some and they are equal. None for no
/// values.
pub fn all_same<T: PartialEq + Clone>(values: &[Option<T>]) -> Option<T> {
    let first = values.first()?.clone()?;
    values
        .iter()
        .all(|v| v.as_ref() == Some(&first))
        .then_some(first)
}

/// Sort names and remove repeats.
pub fn sorted_unique(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn comp(id: i64, parent: Option<i64>, bodies: &[&str]) -> Component {
        Component {
            id,
            name: format!("C{id}"),
            parent,
            bodies: bodies.iter().map(|b| b.to_string()).collect(),
            occurrences: Vec::new(),
        }
    }

    fn row(bom_type: &str, component: i64, count: u64, quantity: Option<(f64, &str)>) -> BomRow {
        BomRow {
            bom_type: bom_type.to_string(),
            components: vec![component],
            count,
            quantity: quantity.map(|(q, u)| (q, u.to_string())),
        }
    }

    #[test]
    fn a_placement_path_gives_its_occurrence_names() {
        assert_eq!(
            occurrence_path("LeafBody (Sub:2/Leaf:1)", "LeafBody"),
            vec!["Sub:2", "Leaf:1"]
        );
        assert_eq!(
            occurrence_path("Ell (2) (Ell (mirror):2)", "Ell (2)"),
            vec!["Ell (mirror):2"]
        );
        assert_eq!(occurrence_path("Normal (Normal:2)", "Normal"), vec!["Normal:2"]);
        assert!(occurrence_path("Ell", "Ell").is_empty());
        assert!(occurrence_path("Ell (2)", "Ell (2)").is_empty());
        assert!(occurrence_path("Normal (Normal:2", "Normal").is_empty());
    }

    #[test]
    fn the_bare_path_takes_the_first_occurrence_of_each_level() {
        let mut sub = comp(2, Some(0), &[]);
        sub.occurrences = vec![occ("Sub:1", None), occ("Sub:2", None)];
        let mut leaf = comp(3, Some(2), &["LeafBody"]);
        leaf.occurrences = vec![occ("Leaf:1", None)];
        let list = vec![comp(0, None, &[]), sub, leaf];
        let chain = owner_chain(3, &list);
        assert_eq!(bare_path(&chain), vec!["Sub:1", "Leaf:1"]);
        assert!(bare_path(&owner_chain(0, &list)).is_empty());
    }

    #[test]
    fn an_occurrence_is_matched_at_its_own_level() {
        let mut sub = comp(2, Some(0), &[]);
        sub.occurrences = vec![occ("Sub:1", None), occ("Sub:2", Some("purchased"))];
        let mut leaf = comp(3, Some(2), &["LeafBody"]);
        leaf.occurrences = vec![occ("Leaf:1", None)];
        let list = vec![comp(0, None, &[]), sub, leaf];
        let chain = owner_chain(3, &list);
        assert_eq!(
            placement_left_out(&["Sub:2".to_string(), "Leaf:1".to_string()], &chain),
            Some("purchased placement")
        );
        assert_eq!(placement_left_out(&["Leaf:1".to_string(), "Sub:2".to_string()], &chain), None);
    }

    #[test]
    fn phantom_and_inseparable_rows_count() {
        let rows = [
            row("phantom", 1, 2, None),
            row("inseparable", 1, 3, None),
            row("reference", 1, 9, None),
        ];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (5, false));
    }

    #[test]
    fn the_pieces_unit_is_not_case_sensitive() {
        let rows = [row("normal", 1, 2, Some((4.0, "Pieces")))];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (4, false));
    }

    #[test]
    fn cut_count_saturates() {
        let rows = [row("normal", 1, u64::MAX, None), row("normal", 1, 5, None)];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (u64::MAX, false));
    }

    fn occ(name: &str, bom_type: Option<&str>) -> Occurrence {
        Occurrence {
            name: name.to_string(),
            bom_type: bom_type.map(str::to_string),
        }
    }

    #[test]
    fn a_purchased_parent_leaves_its_children_out() {
        let list = vec![
            comp(0, None, &[]),
            comp(1, Some(0), &[]),
            comp(2, Some(1), &["Leaf"]),
        ];
        let mut metadata = HashMap::new();
        metadata.insert(
            1,
            Metadata {
                bom_type: Some("purchased".to_string()),
                ..Metadata::default()
            },
        );
        assert_eq!(left_out_reason(2, &list, &metadata), Some("purchased part"));
        assert_eq!(left_out_reason(0, &list, &metadata), None);
    }

    #[test]
    fn a_row_with_pieces_counts_its_quantity() {
        let rows = [row("normal", 1, 2, Some((4.0, "pieces")))];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (4, false));
    }

    #[test]
    fn a_row_with_a_length_unit_counts_its_placements_and_sets_the_flag() {
        let rows = [row("normal", 1, 2, Some((900.0, "mm")))];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (2, true));
    }

    #[test]
    fn purchased_rows_do_not_count() {
        let rows = [row("purchased", 1, 1, None), row("normal", 1, 2, None)];
        let refs: Vec<&BomRow> = rows.iter().collect();
        assert_eq!(cut_count(&refs), (2, false));
    }

    #[test]
    fn all_same_needs_every_value_equal_and_present() {
        assert_eq!(all_same(&[Some(1), Some(1)]), Some(1));
        assert_eq!(all_same(&[Some(1), Some(2)]), None);
        assert_eq!(all_same(&[Some(1), None]), None);
        assert_eq!(all_same::<i64>(&[]), None);
    }

    #[test]
    fn a_body_without_definition_is_its_own_definition() {
        let entry = json!({"name": "Shelf"});
        assert_eq!(
            body_name_and_definition(&entry),
            Some(("Shelf".into(), "Shelf".into()))
        );
        let placed = json!({"name": "P1 (Pair:2)", "definition": "P1"});
        assert_eq!(
            body_name_and_definition(&placed),
            Some(("P1 (Pair:2)".into(), "P1".into()))
        );
    }

    #[test]
    fn an_owner_is_the_non_root_component_that_holds_the_body() {
        let list = vec![comp(0, None, &["RootPanel"]), comp(3, Some(0), &["Ell"])];
        assert_eq!(owner_of("Ell", &list), Some(3));
        assert_eq!(owner_of("RootPanel", &list), None);
    }
}
