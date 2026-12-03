//! Selection shows in both views: the directory tree and the treemap.

use super::*;

fn tree() -> TreeNode {
    let mut root = TreeNode::new_dir("root");
    for (path, size) in [
        ("a/one.txt", 10),
        ("a/deep/two.txt", 20),
        ("a/deep/three.txt", 30),
        ("b/four.txt", 40),
        ("top.bin", 50),
    ] {
        root.insert_scanned(std::path::Path::new(path), size, false, false, None);
    }
    root.sort_children_recursive();
    root
}

fn p(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_string()).collect()
}

fn screen() -> Rect {
    Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))
}

fn input(step: u32) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(screen()),
        time: Some(f64::from(step) / 60.0),
        ..Default::default()
    }
}

fn text_of(shape: &egui::Shape, out: &mut String) {
    match shape {
        egui::Shape::Text(text) => {
            out.push_str(text.galley.text());
            out.push('\n');
        }
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|inner| text_of(inner, out)),
        _ => {}
    }
}

fn all_text(output: &egui::FullOutput) -> String {
    let mut out = String::new();
    for clipped in &output.shapes {
        text_of(&clipped.shape, &mut out);
    }
    out
}

fn rects<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::epaint::RectShape>) {
    match shape {
        egui::Shape::Rect(rect) => out.push(rect),
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|inner| rects(inner, out)),
        _ => {}
    }
}

fn all_rects(output: &egui::FullOutput) -> Vec<&egui::epaint::RectShape> {
    let mut out = Vec::new();
    for clipped in &output.shapes {
        rects(&clipped.shape, &mut out);
    }
    out
}

/// What one frame painted: every text run, and the fill of every rectangle.
struct Frame {
    text: String,
    fills: Vec<Color32>,
}

/// Draw the tree for a few frames and report what the last one painted.
fn run_tree(
    ctx: &egui::Context,
    root: &TreeNode,
    selected: &mut Option<Vec<String>>,
    frames: u32,
) -> Frame {
    let mut hover = None;
    let mut last = None;
    for step in 0..frames {
        let output = ctx.run_ui(input(step), |ui| {
            egui::ScrollArea::both().show(ui, |ui| {
                tree_view_with_path(ui, root, &p(&["root"]), selected, &mut hover, None, None);
            });
        });
        last = Some(Frame {
            text: all_text(&output),
            fills: all_rects(&output).iter().map(|rect| rect.fill).collect(),
        });
        output.drop_without_applying_deltas();
    }
    last.expect("at least one frame")
}

#[test]
fn a_selection_made_elsewhere_opens_the_folders_above_it() {
    let root = tree();
    let ctx = egui::Context::default();

    let mut none = None;
    let closed = run_tree(&ctx, &root, &mut none, 3);
    let closed_text = closed.text;
    assert!(closed_text.contains("a/"), "top level folders are listed");
    assert!(!closed_text.contains("two.txt"), "nested rows start hidden");

    let ctx = egui::Context::default();
    let mut selected = Some(p(&["root", "a", "deep", "two.txt"]));
    let opened = run_tree(&ctx, &root, &mut selected, 3);
    let text = opened.text;
    assert!(
        text.contains("two.txt"),
        "the selected file's row must be visible, got:\n{text}"
    );
    assert!(text.contains("three.txt"), "its siblings show too");
    assert!(
        !text.contains("four.txt"),
        "folders that do not hold the selection stay closed"
    );
    assert_eq!(
        selected,
        Some(p(&["root", "a", "deep", "two.txt"])),
        "drawing the tree must not change the selection"
    );
}

#[test]
fn the_selected_row_is_filled_even_when_the_tree_has_no_focus() {
    let root = tree();
    let ctx = egui::Context::default();
    let fill = ctx.global_style().visuals.selection.bg_fill;

    let mut none = None;
    let plain = run_tree(&ctx, &root, &mut none, 3);
    let plain_fills = plain.fills.iter().filter(|color| **color == fill).count();

    let ctx = egui::Context::default();
    let mut selected = Some(p(&["root", "top.bin"]));
    let lit = run_tree(&ctx, &root, &mut selected, 3);
    let lit_fills = lit.fills.iter().filter(|color| **color == fill).count();

    assert_eq!(plain_fills, 0, "nothing is selected, nothing is filled");
    assert_eq!(lit_fills, 1, "exactly the selected row is filled");
}

#[test]
fn row_index_counts_only_rows_the_tree_draws() {
    let root = tree();
    let open_root_only = |_: &Vec<String>| None;
    // Children of root, sorted: a/, b/, top.bin. Folders start closed.
    assert_eq!(
        visible_row_index(&root, &p(&["root"]), &open_root_only),
        Some(0)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "b"]), &open_root_only),
        Some(2)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "top.bin"]), &open_root_only),
        Some(3)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "a", "one.txt"]), &open_root_only),
        None,
        "a closed folder hides its rows"
    );

    let open_a = |id: &Vec<String>| (id == &p(&["root", "a"])).then_some(true);
    // root, a/, then a's children (deep/, one.txt), then b/, top.bin.
    assert_eq!(
        visible_row_index(&root, &p(&["root", "a", "one.txt"]), &open_a),
        Some(3)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "b"]), &open_a),
        Some(4)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "top.bin"]), &open_a),
        Some(5)
    );
    assert_eq!(
        visible_row_index(&root, &p(&["root", "missing"]), &open_a),
        None
    );
}

/// Draw the map once and return the white ring rectangles it painted.
fn map_rings(root: &TreeNode, selected: Option<Vec<String>>) -> Vec<Rect> {
    let ctx = egui::Context::default();
    let mut selected = selected;
    let mut hover = None;
    let mut space_hover = None;
    let mut delete = None;
    let mut notice = None;
    let mut copy = false;
    let mut rings = Vec::new();
    for step in 0..2 {
        let output = ctx.run_ui(input(step), |ui| {
            let mut actions = TileActions {
                root: std::path::Path::new("/tmp/root"),
                delete: &mut delete,
                notice: &mut notice,
                select_parent_menu: false,
                selection_copy_label: "Copy To Target",
                selection_copy_enabled: false,
                request_selection_copy: &mut copy,
            };
            treemap_view(
                ui,
                root,
                TreemapCtx {
                    selected: &mut selected,
                    hover: &mut hover,
                    space_hover: &mut space_hover,
                    partner_highlight_rel: None,
                },
                egui::Id::unique("map"),
                false,
                None,
                &[],
                false,
                &mut actions,
            );
        });
        rings = all_rects(&output)
            .iter()
            .filter(|rect| {
                rect.stroke.color == SELECTION_RING && rect.stroke.width == SELECTION_RING_WIDTH
            })
            .map(|rect| rect.rect)
            .collect();
        output.drop_without_applying_deltas();
    }
    rings
}

#[test]
fn the_selected_tile_gets_one_ring_and_no_selection_gets_none() {
    let root = tree();
    assert!(map_rings(&root, None).is_empty());

    let rings = map_rings(&root, Some(p(&["root", "top.bin"])));
    assert_eq!(rings.len(), 1, "one ring for one selected file");
    assert!(rings[0].width() > 4.0 && rings[0].height() > 4.0);
}

#[test]
fn a_selected_folder_is_ringed_as_a_whole() {
    let root = tree();
    let file = map_rings(&root, Some(p(&["root", "a", "deep", "two.txt"])));
    let deep = map_rings(&root, Some(p(&["root", "a", "deep"])));
    let a = map_rings(&root, Some(p(&["root", "a"])));
    assert_eq!((file.len(), deep.len(), a.len()), (1, 1, 1));
    assert!(
        a[0].area() > deep[0].area() && deep[0].area() > file[0].area(),
        "each level out encloses the one inside: {a:?} {deep:?} {file:?}"
    );
    assert!(a[0].contains_rect(deep[0]));
    assert!(deep[0].contains_rect(file[0]));
}
