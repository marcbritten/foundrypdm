//! The BOM types of a bill of materials (SolidCraft's five types), and the walk that reads a BOM
//! with them.
//!
//! A use of a child has one type. The uses of the type `normal` are the occurrences that no other
//! count names. The walk gives the entries of a BOM in one of two views.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{BomEdge, BomWalkError, MAX_BOM_LEVELS, MAX_FLAT_BOM_LINES};

/// The type of one use in a BOM. `Normal` is the default.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BomType {
    /// A row. Its contents are walked in the flat view.
    #[default]
    Normal,
    /// No row when the design has parts and no bodies of its own. Its contents count as if placed
    /// in the parent.
    Phantom,
    /// Not counted, and nothing inside it is read.
    Reference,
    /// A row. Nothing inside it is listed.
    Purchased,
    /// A row. Only the purchased parts inside it are rows.
    Inseparable,
}

/// A word that is not one of the five BOM types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownBomType(pub String);

impl std::fmt::Display for UnknownBomType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown BOM type \"{}\"", self.0)
    }
}

impl std::error::Error for UnknownBomType {}

impl BomType {
    /// The five types, in the order of the wire format.
    pub const ALL: [BomType; 5] = [
        BomType::Normal,
        BomType::Phantom,
        BomType::Reference,
        BomType::Purchased,
        BomType::Inseparable,
    ];

    /// The word of the type on the wire and in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            BomType::Normal => "normal",
            BomType::Phantom => "phantom",
            BomType::Reference => "reference",
            BomType::Purchased => "purchased",
            BomType::Inseparable => "inseparable",
        }
    }

    /// The type with this word, or None for any other word.
    pub fn parse(word: &str) -> Option<BomType> {
        BomType::ALL.into_iter().find(|t| t.as_str() == word)
    }
}

impl sqlx::Type<sqlx::Postgres> for BomType {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <String as sqlx::Type<sqlx::Postgres>>::type_info()
    }

    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <String as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}

/// A BOM type is read from its text column. A word that is not one of the five is a decode error.
impl<'r> sqlx::Decode<'r, sqlx::Postgres> for BomType {
    fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        let text = <&str as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
        BomType::parse(text)
            .ok_or_else(|| Box::new(UnknownBomType(text.to_string())) as sqlx::error::BoxDynError)
    }
}

/// How many uses of a reference have each type, except `normal`. The uses of `normal` are the
/// occurrences that the other counts leave. The counts are stored in a version reference or an
/// unresolved reference, and they must add up to at most its occurrences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BomTypeCounts {
    pub phantom: i32,
    pub reference: i32,
    pub purchased: i32,
    pub inseparable: i32,
}

impl BomTypeCounts {
    /// The sum of the four counts, in i64 so that it cannot overflow.
    fn others(&self) -> i64 {
        i64::from(self.phantom)
            + i64::from(self.reference)
            + i64::from(self.purchased)
            + i64::from(self.inseparable)
    }

    /// The uses of `normal` for a reference with `occurrences` uses.
    pub fn normal(&self, occurrences: i32) -> i64 {
        i64::from(occurrences) - self.others()
    }

    /// The count of one type, except `normal`. For `normal`, this gives 0. Use [`Self::normal`].
    pub fn of(&self, bom_type: BomType) -> i32 {
        match bom_type {
            BomType::Normal => 0,
            BomType::Phantom => self.phantom,
            BomType::Reference => self.reference,
            BomType::Purchased => self.purchased,
            BomType::Inseparable => self.inseparable,
        }
    }

    /// Checks a map of type word to count from a client, for a reference with `occurrences` uses of
    /// the given `kind`. A type that the map does not name is `normal`. An unknown word, a negative
    /// count, a sum above `occurrences`, a `normal` count that with the others is not `occurrences`,
    /// and a type other than `normal` with a count above 0 on a drawing are all refused. The error
    /// text has no version or name. The caller adds it.
    pub fn from_map(
        occurrences: i32,
        kind: &str,
        map: Option<&BTreeMap<String, i32>>,
    ) -> Result<Self, String> {
        let mut counts = BomTypeCounts::default();
        // With no map, every use is normal. A bad `occurrences` is refused by its own check.
        let Some(map) = map else {
            return Ok(counts);
        };
        let mut normal_given: Option<i64> = None;
        for (word, count) in map {
            let Some(bom_type) = BomType::parse(word) else {
                return Err(format!(
                    "the BOM type \"{word}\" is not one of normal, phantom, reference, purchased or inseparable"
                ));
            };
            if *count < 0 {
                return Err(format!("the count of the BOM type \"{word}\" is negative"));
            }
            match bom_type {
                BomType::Normal => normal_given = Some(i64::from(*count)),
                BomType::Phantom => counts.phantom = *count,
                BomType::Reference => counts.reference = *count,
                BomType::Purchased => counts.purchased = *count,
                BomType::Inseparable => counts.inseparable = *count,
            }
        }
        if kind == "drawing" && counts.others() > 0 {
            return Err("a drawing has no BOM type other than normal".to_string());
        }
        if counts.others() > i64::from(occurrences) {
            return Err(format!(
                "the BOM types add up to {}, more than its {occurrences} occurrences",
                counts.others()
            ));
        }
        if let Some(normal) = normal_given
            && normal + counts.others() != i64::from(occurrences)
        {
            return Err(format!(
                "the normal count and the other BOM types must add up to its {occurrences} occurrences"
            ));
        }
        Ok(counts)
    }

    /// The map of type word to count that a read shows: every type with a count above 0, `normal`
    /// too. Empty when the occurrences are 0.
    pub fn to_map(&self, occurrences: i32) -> BTreeMap<String, i32> {
        let mut map = BTreeMap::new();
        let normal = self.normal(occurrences);
        if normal > 0
            && let Ok(normal) = i32::try_from(normal)
        {
            map.insert(BomType::Normal.as_str().to_string(), normal);
        }
        for bom_type in BomType::ALL.into_iter().skip(1) {
            if self.of(bom_type) > 0 {
                map.insert(bom_type.as_str().to_string(), self.of(bom_type));
            }
        }
        map
    }
}

/// The view of a BOM walk. `Level` gives the first level lines (the BOM of a release). `Flat`
/// gives the flat list of counted entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BomView {
    Level,
    Flat,
}

/// One entry of a BOM walk. A name that the PDM does not hold has `name` set and no child ids.
/// The quantity is the sum over all paths from the root of the product of the occurrences.
/// `level` is the smallest BOM level of the entry, and `kind` is the kind at that level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BomEntry {
    pub child_item_id: Option<Uuid>,
    pub child_version_id: Option<Uuid>,
    pub name: Option<String>,
    /// "model", "assembly" or "drawing".
    pub kind: String,
    pub bom_type: BomType,
    pub quantity: i64,
    pub level: usize,
    /// False for a reference, and for a phantom with no row. Such an entry is in the level view
    /// only, and only for a direct use of the root.
    pub counted: bool,
}

/// Whether the walk leads on from an edge to its child, in a view. A drawing never leads on. A
/// name never leads on, because the PDM holds no edges of it.
pub fn bom_leads_on(view: BomView, edge: &BomEdge) -> bool {
    if edge.child_version_id.is_none() || edge.kind == "drawing" {
        return false;
    }
    match view {
        BomView::Level => edge.bom_type == BomType::Phantom,
        BomView::Flat => matches!(
            edge.bom_type,
            BomType::Normal | BomType::Phantom | BomType::Inseparable
        ),
    }
}

/// The mode of a walked version. In `PurchasedOnly`, the version is inside an inseparable part,
/// so only its purchased uses are rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    Full,
    PurchasedOnly,
}

/// How the contents of a walked use get their BOM level.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// The contents sit at the level of the use (a phantom).
    Same,
    /// The contents sit one level below the use.
    Next,
}

/// What one edge gives in one view: an entry (`listed`, with its counted flag), and the state
/// that its child is walked in (`walk`).
#[derive(Debug, Clone, Copy)]
struct Rule {
    listed: Option<bool>,
    walk: Option<(Mode, Step)>,
}

/// The rule of one edge, from the state of the version that holds it. `direct` is true for the
/// root's own uses. `has_parts` is true when the child holds a `model` or `assembly` use.
fn edge_rule(view: BomView, mode: Mode, edge: &BomEdge, direct: bool, has_parts: bool) -> Rule {
    let resolved = edge.child_version_id.is_some();
    let phantom_row = edge.child_version_id.is_none()
        || !has_parts
        || edge.own_bodies == Some(true);
    if edge.kind == "drawing" {
        // A drawing is a line of the first level only when the root has it. A drawing inside a
        // phantom is not a line.
        let listed = (view == BomView::Level && direct).then_some(true);
        return Rule { listed, walk: None };
    }
    let walk = |m: Mode, s: Step| resolved.then_some((m, s));
    match (view, mode, edge.bom_type) {
        (BomView::Level, _, BomType::Normal) => Rule { listed: Some(true), walk: None },
        (BomView::Level, _, BomType::Phantom) => Rule {
            listed: if phantom_row {
                Some(true)
            } else {
                direct.then_some(false)
            },
            walk: walk(Mode::Full, Step::Same),
        },
        (BomView::Level, _, BomType::Reference) => {
            Rule { listed: direct.then_some(false), walk: None }
        }
        (BomView::Level, _, BomType::Purchased | BomType::Inseparable) => {
            Rule { listed: Some(true), walk: None }
        }
        (BomView::Flat, Mode::Full, BomType::Normal) => {
            Rule { listed: Some(true), walk: walk(Mode::Full, Step::Next) }
        }
        (BomView::Flat, Mode::Full, BomType::Phantom) => Rule {
            listed: phantom_row.then_some(true),
            walk: walk(Mode::Full, Step::Same),
        },
        (BomView::Flat, Mode::Full, BomType::Reference) => Rule { listed: None, walk: None },
        (BomView::Flat, Mode::Full, BomType::Purchased) => {
            Rule { listed: Some(true), walk: None }
        }
        (BomView::Flat, Mode::Full, BomType::Inseparable) => Rule {
            listed: Some(true),
            walk: walk(Mode::PurchasedOnly, Step::Next),
        },
        (BomView::Flat, Mode::PurchasedOnly, BomType::Normal) => {
            Rule { listed: None, walk: walk(Mode::PurchasedOnly, Step::Next) }
        }
        (BomView::Flat, Mode::PurchasedOnly, BomType::Phantom) => {
            Rule { listed: None, walk: walk(Mode::PurchasedOnly, Step::Same) }
        }
        (BomView::Flat, Mode::PurchasedOnly, BomType::Reference) => {
            Rule { listed: None, walk: None }
        }
        (BomView::Flat, Mode::PurchasedOnly, BomType::Purchased) => {
            Rule { listed: Some(true), walk: None }
        }
        (BomView::Flat, Mode::PurchasedOnly, BomType::Inseparable) => {
            Rule { listed: None, walk: walk(Mode::PurchasedOnly, Step::Next) }
        }
    }
}

/// The state of a walked version at one depth: the sum of the path products to it, and the
/// smallest BOM level of its contents.
#[derive(Debug, Clone, Copy)]
struct Node {
    mult: i64,
    level: usize,
}

/// The key of one entry: the child version or name, whether it is a drawing, and the type.
type EntryKey = (Option<Uuid>, Option<String>, bool, BomType);

/// One entry while the walk runs.
struct Acc {
    child_item_id: Option<Uuid>,
    quantity: i64,
    level: usize,
    kind: String,
    counted: bool,
}

/// Walks a BOM from `root` in a view, level by level. `levels[0]` holds the edges of `root`, and
/// `levels[n]` the edges of the versions that level `n-1` leads on to (see [`bom_leads_on`]). A
/// walk with more than [`MAX_BOM_LEVELS`] levels is refused, and so is one with more than
/// [`MAX_FLAT_BOM_LINES`] entries. The first-level view also refuses a quantity above `i32::MAX`.
///
/// The entries are sorted by BOM level, then by item id, version id, name, type and kind.
pub fn bom_walk(
    root: Uuid,
    levels: &[Vec<BomEdge>],
    view: BomView,
) -> Result<Vec<BomEntry>, BomWalkError> {
    if levels.len() > MAX_BOM_LEVELS {
        return Err(BomWalkError::TooDeep);
    }
    let mut frontier: HashMap<(Uuid, Mode), Node> = HashMap::new();
    frontier.insert((root, Mode::Full), Node { mult: 1, level: 1 });
    let mut acc: HashMap<EntryKey, Acc> = HashMap::new();
    for (index, edges) in levels.iter().enumerate() {
        let direct = index == 0;
        let mut by_from: HashMap<Uuid, Vec<&BomEdge>> = HashMap::new();
        for edge in edges {
            by_from.entry(edge.from).or_default().push(edge);
        }
        // The versions that hold a model or assembly use in the next level. A phantom is a row
        // when none of these is there.
        let with_parts: HashSet<Uuid> = levels
            .get(index + 1)
            .into_iter()
            .flatten()
            .filter(|e| e.kind == "model" || e.kind == "assembly")
            .map(|e| e.from)
            .collect();
        let mut next: HashMap<(Uuid, Mode), Node> = HashMap::new();
        for ((version, mode), node) in &frontier {
            let Some(list) = by_from.get(version) else {
                continue;
            };
            for edge in list {
                let has_parts = edge.child_version_id.is_some_and(|c| with_parts.contains(&c));
                let rule = edge_rule(view, *mode, edge, direct, has_parts);
                if let Some(counted) = rule.listed {
                    let quantity = node
                        .mult
                        .checked_mul(i64::from(edge.occurrences))
                        .ok_or(BomWalkError::Overflow)?;
                    let key: EntryKey = (
                        edge.child_version_id,
                        edge.name.clone(),
                        edge.kind == "drawing",
                        edge.bom_type,
                    );
                    match acc.get_mut(&key) {
                        Some(entry) => {
                            entry.quantity = entry
                                .quantity
                                .checked_add(quantity)
                                .ok_or(BomWalkError::Overflow)?;
                            if (node.level, edge.kind.as_str())
                                < (entry.level, entry.kind.as_str())
                            {
                                entry.level = node.level;
                                entry.kind = edge.kind.clone();
                            }
                        }
                        None => {
                            acc.insert(
                                key,
                                Acc {
                                    child_item_id: edge.child_item_id,
                                    quantity,
                                    level: node.level,
                                    kind: edge.kind.clone(),
                                    counted,
                                },
                            );
                            if acc.len() > MAX_FLAT_BOM_LINES {
                                return Err(BomWalkError::TooLarge);
                            }
                        }
                    }
                }
                if let (Some((child_mode, step)), Some(child)) = (rule.walk, edge.child_version_id)
                {
                    let mult = node
                        .mult
                        .checked_mul(i64::from(edge.occurrences))
                        .ok_or(BomWalkError::Overflow)?;
                    let level = match step {
                        Step::Same => node.level,
                        Step::Next => node.level + 1,
                    };
                    match next.get_mut(&(child, child_mode)) {
                        Some(state) => {
                            state.mult = state
                                .mult
                                .checked_add(mult)
                                .ok_or(BomWalkError::Overflow)?;
                            state.level = state.level.min(level);
                        }
                        None => {
                            next.insert((child, child_mode), Node { mult, level });
                        }
                    }
                }
            }
        }
        frontier = next;
    }
    let mut out: Vec<BomEntry> = acc
        .into_iter()
        .map(|((version, name, drawing, bom_type), entry)| BomEntry {
            child_item_id: entry.child_item_id,
            child_version_id: version,
            name,
            kind: if drawing { "drawing".to_string() } else { entry.kind },
            bom_type,
            quantity: entry.quantity,
            level: entry.level,
            counted: entry.counted,
        })
        .collect();
    // The first level holds the quantities of a release, which the release stores as an i32.
    if view == BomView::Level && out.iter().any(|e| i32::try_from(e.quantity).is_err()) {
        return Err(BomWalkError::Overflow);
    }
    out.sort_by(|a, b| {
        (a.level, a.child_item_id, a.child_version_id, &a.name, a.bom_type, &a.kind).cmp(&(
            b.level,
            b.child_item_id,
            b.child_version_id,
            &b.name,
            b.bom_type,
            &b.kind,
        ))
    });
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod bom_walk_tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A resolved edge from `from` to the version `child`, with its item at +1000.
    fn edge(from: u128, child: u128, occurrences: i32, bom_type: BomType) -> BomEdge {
        BomEdge {
            from: id(from),
            child_item_id: Some(id(child + 1000)),
            child_version_id: Some(id(child)),
            name: None,
            kind: "model".to_string(),
            occurrences,
            bom_type,
            own_bodies: None,
        }
    }

    /// A name edge from `from` to a file that the PDM does not hold.
    fn name(from: u128, name: &str, occurrences: i32, bom_type: BomType) -> BomEdge {
        BomEdge {
            from: id(from),
            child_item_id: None,
            child_version_id: None,
            name: Some(name.to_string()),
            kind: "model".to_string(),
            occurrences,
            bom_type,
            own_bodies: None,
        }
    }

    /// The levels of a walk, built as the database builds them: each level holds the edges of the
    /// versions that the level before leads on to.
    fn levels_for(root: Uuid, all: &[BomEdge], view: BomView) -> Vec<Vec<BomEdge>> {
        let mut levels = Vec::new();
        let mut frontier = vec![root];
        while !frontier.is_empty() {
            let edges: Vec<BomEdge> =
                all.iter().filter(|e| frontier.contains(&e.from)).cloned().collect();
            if edges.is_empty() {
                break;
            }
            let mut next: Vec<Uuid> = edges
                .iter()
                .filter(|e| bom_leads_on(view, e))
                .filter_map(|e| e.child_version_id)
                .collect();
            next.sort();
            next.dedup();
            levels.push(edges);
            frontier = next;
        }
        levels
    }

    fn find(entries: &[BomEntry], version: u128, bom_type: BomType) -> &BomEntry {
        entries
            .iter()
            .find(|e| e.child_version_id == Some(id(version)) && e.bom_type == bom_type)
            .expect("the entry")
    }

    fn find_name<'a>(entries: &'a [BomEntry], name: &str, bom_type: BomType) -> &'a BomEntry {
        entries
            .iter()
            .find(|e| e.name.as_deref() == Some(name) && e.bom_type == bom_type)
            .expect("the name entry")
    }

    /// The tree of `gate-logs/bom-types/designs.sh`. Versions: 1 root, 2 bolt, 3 cover, 4 label
    /// (phantom with bodies), 5 sub_n, 6 sub_ph (phantom), 7 sub_ref, 8 sub_pu, 9 sub_in, 10 plate,
    /// 11 nut, 12 bearing, 13 tube, 14 sub_deep.
    fn design_tree() -> Vec<BomEdge> {
        let mut label = edge(1, 4, 1, BomType::Phantom);
        label.own_bodies = Some(true);
        vec![
            edge(1, 2, 3, BomType::Normal),
            edge(1, 2, 1, BomType::Reference),
            edge(1, 2, 1, BomType::Purchased),
            name(1, "far.sc", 2, BomType::Normal),
            name(1, "far.sc", 1, BomType::Reference),
            edge(1, 3, 1, BomType::Normal),
            label,
            edge(1, 5, 2, BomType::Normal),
            edge(1, 6, 3, BomType::Phantom),
            edge(1, 7, 1, BomType::Reference),
            edge(1, 8, 1, BomType::Purchased),
            edge(1, 9, 2, BomType::Inseparable),
            // sub_n: a plate and two bolts
            edge(5, 10, 1, BomType::Normal),
            edge(5, 2, 2, BomType::Normal),
            // sub_ph: four bolts and four nuts
            edge(6, 2, 4, BomType::Normal),
            edge(6, 11, 4, BomType::Normal),
            // sub_pu: two gears (not in the tree) and six bolts, all inside a purchased part
            edge(8, 2, 6, BomType::Normal),
            // sub_in: three tubes, two bearings and a sub_deep
            edge(9, 13, 3, BomType::Normal),
            edge(9, 12, 2, BomType::Purchased),
            edge(9, 14, 1, BomType::Normal),
            // sub_deep: a tube and a bearing
            edge(14, 13, 1, BomType::Normal),
            edge(14, 12, 1, BomType::Purchased),
        ]
    }

    #[test]
    fn the_level_view_of_the_design_tree_gives_the_expected_rows() {
        let edges = design_tree();
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert_eq!(find(&entries, 2, BomType::Normal).quantity, 15);
        assert_eq!(find(&entries, 2, BomType::Purchased).quantity, 1);
        assert_eq!(find(&entries, 11, BomType::Normal).quantity, 12);
        assert_eq!(find(&entries, 5, BomType::Normal).quantity, 2);
        assert_eq!(find(&entries, 8, BomType::Purchased).quantity, 1);
        assert_eq!(find(&entries, 9, BomType::Inseparable).quantity, 2);
        assert_eq!(find(&entries, 3, BomType::Normal).quantity, 1);
        assert_eq!(find(&entries, 4, BomType::Phantom).quantity, 1);
        assert_eq!(find_name(&entries, "far.sc", BomType::Normal).quantity, 2);
        // Not counted: the bolt reference, the sub_ref reference, the sub_ph phantom (no row),
        // and the outside name reference.
        assert_eq!(find(&entries, 2, BomType::Reference).quantity, 1);
        assert!(!find(&entries, 2, BomType::Reference).counted);
        assert_eq!(find(&entries, 7, BomType::Reference).quantity, 1);
        assert_eq!(find(&entries, 6, BomType::Phantom).quantity, 3);
        assert!(!find(&entries, 6, BomType::Phantom).counted);
        assert_eq!(find_name(&entries, "far.sc", BomType::Reference).quantity, 1);
        // Nothing below a normal part, a purchased part or an inseparable part.
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(10))));
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(12))));
        // Thirteen lines: nine counted rows and four lines that are not counted.
        assert_eq!(entries.len(), 13);
    }

    #[test]
    fn the_flat_view_of_the_design_tree_gives_the_expected_rows() {
        let edges = design_tree();
        let levels = levels_for(id(1), &edges, BomView::Flat);
        let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
        assert_eq!(find(&entries, 2, BomType::Normal).quantity, 19);
        assert_eq!(find(&entries, 2, BomType::Purchased).quantity, 1);
        assert_eq!(find(&entries, 11, BomType::Normal).quantity, 12);
        assert_eq!(find(&entries, 10, BomType::Normal).quantity, 2);
        assert_eq!(find(&entries, 5, BomType::Normal).quantity, 2);
        assert_eq!(find(&entries, 8, BomType::Purchased).quantity, 1);
        assert_eq!(find(&entries, 9, BomType::Inseparable).quantity, 2);
        assert_eq!(find(&entries, 12, BomType::Purchased).quantity, 6);
        assert_eq!(find(&entries, 3, BomType::Normal).quantity, 1);
        assert_eq!(find(&entries, 4, BomType::Phantom).quantity, 1);
        assert_eq!(find_name(&entries, "far.sc", BomType::Normal).quantity, 2);
        // Nothing else: no reference, no phantom with no row, no tube, no sub_deep.
        assert!(entries.iter().all(|e| e.counted));
        assert_eq!(entries.len(), 11);
    }

    #[test]
    fn a_phantom_contents_keep_the_phantom_level_and_a_normal_contents_go_one_lower() {
        let edges = design_tree();
        let levels = levels_for(id(1), &edges, BomView::Flat);
        let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
        // The nut is under the phantom sub_ph (level 1). The plate is under sub_n (level 1), so
        // it sits one level below.
        assert_eq!(find(&entries, 11, BomType::Normal).level, 1);
        assert_eq!(find(&entries, 10, BomType::Normal).level, 2);
    }

    #[test]
    fn a_phantom_reached_twice_adds_both_paths() {
        // Root uses A twice, and A and B both use phantom P once: P is 2 uses, and C under it is
        // 2 x 3 = 6 uses.
        let edges = vec![
            edge(1, 20, 2, BomType::Phantom),
            edge(1, 21, 1, BomType::Phantom),
            edge(20, 22, 1, BomType::Phantom),
            edge(21, 22, 1, BomType::Phantom),
            edge(22, 23, 3, BomType::Normal),
        ];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert_eq!(find(&entries, 23, BomType::Normal).quantity, (2 + 1) * 3);
        // Phantom 22 has parts, so it is no row, and only the direct uses of the root are listed.
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(22))));
    }

    #[test]
    fn a_phantom_with_bodies_of_its_own_is_a_row_and_its_contents_count() {
        let mut phantom = edge(1, 30, 1, BomType::Phantom);
        phantom.own_bodies = Some(true);
        let edges = vec![phantom, edge(30, 31, 2, BomType::Normal)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert!(find(&entries, 30, BomType::Phantom).counted);
        assert_eq!(find(&entries, 31, BomType::Normal).quantity, 2);
    }

    #[test]
    fn in_the_flat_view_a_phantom_with_bodies_of_its_own_is_a_row_too() {
        for (own, row) in [(Some(true), true), (Some(false), false), (None, false)] {
            let mut phantom = edge(1, 30, 3, BomType::Phantom);
            phantom.own_bodies = own;
            let edges = vec![phantom, edge(30, 31, 2, BomType::Normal)];
            let levels = levels_for(id(1), &edges, BomView::Flat);
            let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
            assert_eq!(entries.iter().any(|e| e.child_version_id == Some(id(30))), row, "{own:?}");
            assert_eq!(find(&entries, 31, BomType::Normal).quantity, 6);
        }
    }

    /// A reference inside a phantom is still something that the phantom holds. So the phantom is a
    /// row only for bodies of its own, as in SolidCraft.
    #[test]
    fn a_phantom_that_holds_only_a_reference_is_a_row_only_with_bodies_of_its_own() {
        for (own, row) in [(Some(true), true), (Some(false), false), (None, false)] {
            let mut phantom = edge(1, 30, 1, BomType::Phantom);
            phantom.own_bodies = own;
            let edges = vec![phantom, edge(30, 31, 2, BomType::Reference)];
            let levels = levels_for(id(1), &edges, BomView::Level);
            let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
            assert_eq!(entries.len(), 1, "the reference inside is no line of the parent");
            assert_eq!(find(&entries, 30, BomType::Phantom).counted, row, "{own:?}");
        }
    }

    #[test]
    fn a_phantom_without_bodies_of_its_own_and_with_parts_is_not_a_row() {
        let edges = vec![edge(1, 40, 1, BomType::Phantom), edge(40, 41, 1, BomType::Normal)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert!(!find(&entries, 40, BomType::Phantom).counted);
        assert!(find(&entries, 41, BomType::Normal).counted);
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn a_phantom_with_no_parts_is_a_row_when_the_bodies_are_unknown() {
        let edges = vec![edge(1, 45, 2, BomType::Phantom)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        let phantom = find(&entries, 45, BomType::Phantom);
        assert!(phantom.counted, "no parts: the phantom is a row");
        assert_eq!(phantom.quantity, 2);
    }

    #[test]
    fn a_phantom_that_says_no_bodies_with_parts_is_not_a_row() {
        let mut phantom = edge(1, 46, 1, BomType::Phantom);
        phantom.own_bodies = Some(false);
        let edges = vec![phantom, edge(46, 47, 1, BomType::Normal)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert!(!find(&entries, 46, BomType::Phantom).counted, "parts and no bodies: no row");
    }

    #[test]
    fn a_phantom_inside_an_inseparable_gives_no_row_but_its_purchased_parts_do() {
        let edges = vec![
            edge(1, 50, 1, BomType::Inseparable),
            edge(50, 51, 2, BomType::Phantom),
            edge(51, 52, 1, BomType::Purchased),
            edge(51, 53, 1, BomType::Normal),
        ];
        let levels = levels_for(id(1), &edges, BomView::Flat);
        let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(51))));
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(53))));
        assert_eq!(find(&entries, 52, BomType::Purchased).quantity, 2);
    }

    #[test]
    fn an_inseparable_inside_a_purchased_part_is_not_walked() {
        let edges = vec![
            edge(1, 60, 1, BomType::Purchased),
            edge(60, 61, 1, BomType::Inseparable),
            edge(61, 62, 1, BomType::Purchased),
        ];
        let levels = levels_for(id(1), &edges, BomView::Flat);
        let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(find(&entries, 60, BomType::Purchased).quantity, 1);
    }

    #[test]
    fn a_purchased_part_inside_a_normal_inside_an_inseparable_is_a_row() {
        let edges = vec![
            edge(1, 70, 1, BomType::Inseparable),
            edge(70, 71, 3, BomType::Normal),
            edge(71, 72, 2, BomType::Purchased),
        ];
        let levels = levels_for(id(1), &edges, BomView::Flat);
        let entries = bom_walk(id(1), &levels, BomView::Flat).unwrap();
        assert_eq!(find(&entries, 72, BomType::Purchased).quantity, 6);
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(71))));
    }

    #[test]
    fn a_version_with_three_types_gives_one_entry_for_each_type() {
        let edges = vec![
            edge(1, 80, 1, BomType::Normal),
            edge(1, 80, 1, BomType::Purchased),
            edge(1, 80, 1, BomType::Reference),
        ];
        // The three edges of one version: a real BOM has one edge per type, so build them with a
        // count each.
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(find(&entries, 80, BomType::Normal).quantity, 1);
        assert!(!find(&entries, 80, BomType::Reference).counted);
    }

    #[test]
    fn a_name_phantom_is_a_row_and_its_contents_are_not_read() {
        let edges = vec![name(1, "far.sc", 2, BomType::Phantom)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        let far = find_name(&entries, "far.sc", BomType::Phantom);
        assert!(far.counted);
        assert_eq!(far.quantity, 2);
        assert!(bom_walk(id(1), &levels, BomView::Flat).unwrap().iter().any(|e| e.name.is_some()));
    }

    #[test]
    fn a_drawing_inside_a_phantom_is_not_a_line_but_a_root_drawing_is() {
        let mut root_drawing = edge(1, 90, 1, BomType::Normal);
        root_drawing.kind = "drawing".to_string();
        let mut inner_drawing = edge(91, 92, 1, BomType::Normal);
        inner_drawing.kind = "drawing".to_string();
        let edges = vec![root_drawing, edge(1, 91, 1, BomType::Phantom), inner_drawing];
        let levels = levels_for(id(1), &edges, BomView::Level);
        let entries = bom_walk(id(1), &levels, BomView::Level).unwrap();
        assert!(entries.iter().any(|e| e.child_version_id == Some(id(90)) && e.kind == "drawing"));
        assert!(entries.iter().all(|e| e.child_version_id != Some(id(92))));
    }

    #[test]
    fn a_quantity_that_overflows_through_a_phantom_is_refused() {
        let edges = vec![
            edge(1, 100, i32::MAX, BomType::Phantom),
            edge(100, 101, i32::MAX, BomType::Normal),
            edge(101, 102, i32::MAX, BomType::Normal),
        ];
        let levels = levels_for(id(1), &edges, BomView::Flat);
        assert_eq!(bom_walk(id(1), &levels, BomView::Flat), Err(BomWalkError::Overflow));
    }

    #[test]
    fn a_first_level_quantity_above_i32_is_refused() {
        // A phantom with the largest count, and a part under it used twice: 2 x i32::MAX does not
        // fit the i32 that a release stores.
        let edges = vec![edge(1, 103, i32::MAX, BomType::Phantom), edge(103, 104, 2, BomType::Normal)];
        let levels = levels_for(id(1), &edges, BomView::Level);
        assert_eq!(bom_walk(id(1), &levels, BomView::Level), Err(BomWalkError::Overflow));
        let flat = levels_for(id(1), &edges, BomView::Flat);
        assert!(bom_walk(id(1), &flat, BomView::Flat).is_ok(), "the flat view keeps i64");
    }

    #[test]
    fn a_tree_of_normal_uses_gives_the_flat_list_as_before() {
        let edges = vec![
            edge(1, 110, 3, BomType::Normal),
            edge(110, 111, 2, BomType::Normal),
            edge(1, 111, 1, BomType::Normal),
        ];
        let flat = bom_walk(id(1), &levels_for(id(1), &edges, BomView::Flat), BomView::Flat).unwrap();
        let q = |n: u128| flat.iter().find(|e| e.child_version_id == Some(id(n))).unwrap().quantity;
        assert_eq!(q(110), 3);
        assert_eq!(q(111), 3 * 2 + 1);
    }

    #[test]
    fn from_map_accepts_a_map_with_normal_and_the_rest() {
        let map = BTreeMap::from([("normal".to_string(), 2), ("reference".to_string(), 1)]);
        let counts = BomTypeCounts::from_map(3, "model", Some(&map)).unwrap();
        assert_eq!(counts.reference, 1);
        assert_eq!(counts.normal(3), 2);
        assert_eq!(counts.to_map(3), map);
    }

    #[test]
    fn from_map_refuses_each_bad_map() {
        let unknown = BTreeMap::from([("bogus".to_string(), 1)]);
        assert!(BomTypeCounts::from_map(1, "model", Some(&unknown)).is_err());
        let negative = BTreeMap::from([("phantom".to_string(), -1)]);
        assert!(BomTypeCounts::from_map(1, "model", Some(&negative)).is_err());
        let too_many = BTreeMap::from([("phantom".to_string(), 2), ("purchased".to_string(), 2)]);
        assert!(BomTypeCounts::from_map(3, "model", Some(&too_many)).is_err());
        let normal_wrong = BTreeMap::from([("normal".to_string(), 1), ("phantom".to_string(), 1)]);
        assert!(BomTypeCounts::from_map(3, "model", Some(&normal_wrong)).is_err());
        let on_drawing = BTreeMap::from([("purchased".to_string(), 1)]);
        assert!(BomTypeCounts::from_map(1, "drawing", Some(&on_drawing)).is_err());
    }

    #[test]
    fn from_map_without_a_map_is_all_normal() {
        let counts = BomTypeCounts::from_map(4, "model", None).unwrap();
        assert_eq!(counts, BomTypeCounts::default());
        assert_eq!(counts.normal(4), 4);
        assert!(counts.to_map(4).get("normal") == Some(&4));
    }

    #[test]
    fn bom_type_words_round_trip() {
        for t in BomType::ALL {
            assert_eq!(BomType::parse(t.as_str()), Some(t));
        }
        assert_eq!(BomType::parse("Normal"), None);
        assert_eq!(BomType::default(), BomType::Normal);
    }

    #[test]
    fn leads_on_follows_the_view() {
        let phantom = edge(1, 2, 1, BomType::Phantom);
        let inseparable = edge(1, 2, 1, BomType::Inseparable);
        let purchased = edge(1, 2, 1, BomType::Purchased);
        assert!(bom_leads_on(BomView::Level, &phantom));
        assert!(!bom_leads_on(BomView::Level, &inseparable));
        assert!(bom_leads_on(BomView::Flat, &inseparable));
        assert!(!bom_leads_on(BomView::Flat, &purchased));
        assert!(!bom_leads_on(BomView::Flat, &name(1, "x", 1, BomType::Normal)));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod bom_line_type_tests {
    use super::*;
    use crate::{BomLine, BomWarning, bom_compare, bom_counts, bom_warnings};

    /// A resolved line for part `pn` with the given type, released production unless `release` is
    /// false.
    fn line(pn: u128, kind: &str, bom_type: BomType, release: bool) -> BomLine {
        BomLine {
            child_item_id: Some(Uuid::from_u128(pn + 1000)),
            child_version_id: Some(Uuid::from_u128(pn)),
            version: Some(1),
            name: None,
            kind: kind.to_string(),
            occurrences: 1,
            part_number: format!("P-{pn}"),
            description: String::new(),
            release_id: release.then(|| Uuid::from_u128(pn + 5000)),
            release_label: release.then(|| "A".to_string()),
            release_kind: release.then(|| "production".to_string()),
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: Some(true),
            obsolete: false,
            quantity: None,
            level: None,
            bom_type,
            counted: true,
            own_bodies: None,
        }
    }

    fn name_line(name: &str, bom_type: BomType) -> BomLine {
        BomLine {
            child_item_id: None,
            child_version_id: None,
            version: None,
            name: Some(name.to_string()),
            kind: "model".to_string(),
            occurrences: 1,
            part_number: String::new(),
            description: String::new(),
            release_id: None,
            release_label: None,
            release_kind: None,
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: None,
            obsolete: false,
            quantity: None,
            level: None,
            bom_type,
            counted: true,
            own_bodies: None,
        }
    }

    fn codes(warnings: &[BomWarning]) -> Vec<&str> {
        warnings.iter().map(|w| w.code.as_str()).collect()
    }

    #[test]
    fn a_reference_line_never_warns() {
        let mut reference = line(1, "model", BomType::Reference, false);
        reference.counted = false;
        reference.obsolete = true;
        let name = name_line("far.sc", BomType::Reference);
        assert!(bom_warnings(&[reference, name], false).is_empty());
    }

    #[test]
    fn a_purchased_line_needs_no_release_only_with_the_setting() {
        let purchased = line(2, "model", BomType::Purchased, false);
        assert_eq!(codes(&bom_warnings(std::slice::from_ref(&purchased), false)), ["child_unreleased"]);
        assert!(bom_warnings(std::slice::from_ref(&purchased), true).is_empty());
        // An obsolete purchased part still warns.
        let mut obsolete = purchased.clone();
        obsolete.obsolete = true;
        assert_eq!(codes(&bom_warnings(&[obsolete], true)), ["child_obsolete"]);
    }

    #[test]
    fn a_purchased_name_still_warns_with_the_setting() {
        let warnings = bom_warnings(&[name_line("gear.sc", BomType::Purchased)], true);
        assert_eq!(codes(&warnings), ["unresolved_reference"]);
    }

    #[test]
    fn a_phantom_without_a_row_and_unknown_bodies_gives_the_bodies_warning() {
        let mut phantom = line(3, "model", BomType::Phantom, true);
        phantom.counted = false;
        assert_eq!(codes(&bom_warnings(std::slice::from_ref(&phantom), false)), ["phantom_bodies_unknown"]);
        phantom.own_bodies = Some(false);
        assert!(bom_warnings(std::slice::from_ref(&phantom), false).is_empty());
    }

    #[test]
    fn a_counted_phantom_gives_no_bodies_warning() {
        let phantom = line(4, "model", BomType::Phantom, true);
        assert!(bom_warnings(&[phantom], false).is_empty());
    }

    #[test]
    fn counts_split_the_rows_from_the_lines_that_are_not_counted() {
        let mut reference = line(5, "model", BomType::Reference, false);
        reference.counted = false;
        let lines = [line(6, "model", BomType::Normal, true), reference];
        let counts = bom_counts(&lines, false);
        assert_eq!(counts.parts, 1);
        assert_eq!(counts.not_counted, 1);
        assert_eq!(counts.warnings, 0);
    }

    #[test]
    fn compare_takes_only_counted_rows_and_reports_a_type_change() {
        let a = [line(7, "model", BomType::Normal, true), line(7, "model", BomType::Purchased, true)];
        let mut b_counted = line(7, "model", BomType::Normal, true);
        b_counted.occurrences = 2;
        let b = [b_counted];
        let entries = bom_compare(&a, &b);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "changed");
        // Both sides sum to 2, so only the split differs.
        assert_eq!(entries[0].changes, ["bom_type"]);
        let side = entries[0].a.as_ref().unwrap();
        assert_eq!(side.bom_types.get("purchased"), Some(&1));
    }

    #[test]
    fn compare_flags_a_split_change_when_the_quantity_is_the_same() {
        let mut a = line(8, "model", BomType::Normal, true);
        a.occurrences = 2;
        let mut b_one = line(8, "model", BomType::Normal, true);
        b_one.occurrences = 1;
        let mut b_two = line(8, "model", BomType::Purchased, true);
        b_two.occurrences = 1;
        let entries = bom_compare(&[a], &[b_one, b_two]);
        assert_eq!(entries[0].changes, ["bom_type"]);
    }
}
