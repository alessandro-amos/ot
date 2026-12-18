use std::path::Path;

use super::*;
use crate::check::Rule;

fn write(base: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let p = base.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

const CONFIG: &str = r#"
libraries = [
  { dir = "ui/base", import = ["@acme/ui", "@acme/ui/base"], named = true, name = "base" },
  { dir = "ui/blocks", import = "@acme/blocks" },
]
apps = ["apps/*/src"]
replace = { button = "AButton", input = "AField" }
ignore = ["**/__tests__/**"]
"#;

const BUTTON: &str = r#"<script setup lang="ts">
/**
 * A button for actions. Use it for every clickable command.
 */
import { computed } from 'vue'
import type { IconName } from 'icon-pkg'

interface Base {
  /** Shown while waiting */
  loading?: boolean
}

interface Props extends Base {
  /** Visual size */
  size?: 'sm' | 'md'
  label: string
  icon?: IconName
}

const props = withDefaults(defineProps<Props>(), { size: 'sm', loading: false })
const emit = defineEmits<{
  /** Clicked and not disabled */
  (e: 'press', event: MouseEvent): void
  (e: 'hover'): void
}>()
const open = defineModel<boolean>('open', { default: false })
defineSlots<{
  /** The label */
  default(props: { size: string }): any
  prefix(): any
}>()
defineExpose({ focus, blur: () => {} })
</script>

<template>
  <button :class="props.size"><slot name="prefix" /><slot /></button>
</template>
"#;

const CARD: &str = r#"<!-- A card that groups related content. -->
<template>
  <section>
    <header><slot name="title" :level="2" /></header>
    <template v-if="x"><slot /></template>
  </section>
</template>

<script lang="ts">
import { defineComponent } from 'vue'
import { cardProps } from './props'

export default defineComponent({
  name: 'ACard',
  props: { ...cardProps, flat: Boolean },
  emits: ['close', 'open'],
})
</script>
"#;

const CARD_PROPS: &str = r"import type { PropType } from 'vue'
const tone = { type: String as PropType<'info' | 'warn'>, default: 'info' }
export const cardProps = {
  /** Card tone */
  tone,
  /** Heading */
  title: { type: String, required: true },
  items: { type: Array as PropType<string[]>, default: () => [] },
}
";

const FIELD: &str = r"<script setup lang='ts'>
import type { FieldProps } from 'forms-pkg'
defineProps<FieldProps>()
</script>
<template><input /></template>
";

const PAGE: &str = r#"<template>
  <!-- <button> in a comment is fine -->
  <div class="p-4 w-[320px] data-[state=open]:opacity-50 md:bg-[#fff]">
    <AButton label="Save" size="md" @press="save" />
    <AButton label="Go" />
    <a-button :label="t" icon="plus" v-model:open="o" />
    <ACard title="T" #title>x</ACard>
    <button class="x">raw</button>
    <input type="hidden" name="k" />
    <input v-model="q" />
    <template #add>slot shorthand, not a color</template>
    <div :style="{ color: '#123456' }" style="width: 10px" />
    <span style="border-radius: 4px">r</span>
    <span :style="{ width: w + 'px' }">ok</span>
    <i>&#123;</i>
  </div>
</template>

<script setup lang="ts">
import { AButton } from '@acme/ui'
import ACard from '@acme/blocks/ACard.vue'
// const c = '#abcdef' is a comment
const color = '#ff00aa'
</script>

<style>
.x { color: #fafafa; }
</style>
"#;

fn project() -> (tempfile::TempDir, Vue) {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            ("ui/base/AButton/AButton.vue", BUTTON),
            ("ui/base/AField.vue", FIELD),
            ("ui/blocks/ACard.vue", CARD),
            ("ui/blocks/props.ts", CARD_PROPS),
            (
                "ui/blocks/__tests__/Fake.vue",
                "<template><div/></template>",
            ),
            (
                "ui/blocks/panel/APanel.vue",
                "<template><div><slot /></div></template>",
            ),
            (
                "ui/blocks/panel/README.md",
                "# panel\n\n| a | b |\n\nA side panel. It slides in.\n",
            ),
            ("apps/one/src/Page.vue", PAGE),
            (
                "apps/two/src/Other.vue",
                "<template><AButton label=\"x\" :loading=\"l\" /></template>\n<script setup>\nimport { AButton as AButton } from '@acme/ui/base'\n</script>\n",
            ),
            (
                "apps/two/src/Local.vue",
                "<template><AButton /></template>\n<script setup>\nimport AButton from './AButton.vue'\n</script>\n",
            ),
        ],
    );
    let vue = vue(tmp.path(), CONFIG);
    (tmp, vue)
}

fn vue(dir: &Path, config: &str) -> Vue {
    let options: Options = toml::from_str(config).unwrap();
    Vue::new(Root::new(dir).unwrap(), &options).unwrap()
}

fn list(vue: &Vue, pattern: Option<&str>) -> Page<ComponentSummary> {
    vue.list(&ComponentsArgs {
        pattern: pattern.map(str::to_owned),
        ..ComponentsArgs::default()
    })
    .unwrap()
}

fn detail(vue: &Vue, name: &str) -> ComponentDetail {
    let mut page = vue
        .detail(ComponentArgs {
            names: OneOrMany::One(name.into()),
        })
        .unwrap();
    assert_eq!(page.items.len(), 1, "{:?}", page.errors);
    page.items.remove(0)
}

fn check(vue: &Vue, path: &str) -> Vec<Violation> {
    vue.violations(CheckArgs {
        paths: Some(OneOrMany::One(path.into())),
        ..CheckArgs::default()
    })
    .unwrap()
    .items
}

#[test]
fn components_have_import_lines_summaries_and_uses() {
    let (_tmp, vue) = project();
    let page = list(&vue, None);
    let names: Vec<&str> = page.items.iter().map(|c| c.name.as_str()).collect();
    // Most used first; `__tests__` ignored.
    assert_eq!(names, ["AButton", "ACard", "AField", "APanel"]);
    let b = &page.items[0];
    assert_eq!(b.import, "import { AButton } from '@acme/ui'");
    assert_eq!(b.file, "ui/base/AButton/AButton.vue");
    assert_eq!(b.summary.as_deref(), Some("A button for actions."));
    assert_eq!(b.props, ["size", "label", "icon", "loading", "open"]);
    // Two named imports (`@acme/ui`, `@acme/ui/base`), one kebab tag; the local AButton.vue in
    // apps/two is someone else's.
    assert_eq!(b.uses, 4);
    let card = &page.items[1];
    assert_eq!(card.import, "import ACard from '@acme/blocks/ACard.vue'");
    assert_eq!(
        card.summary.as_deref(),
        Some("A card that groups related content.")
    );
    assert_eq!(card.uses, 1);
    let panel = &page.items[3];
    assert_eq!(panel.summary.as_deref(), Some("A side panel."));
}

#[test]
fn match_ranks_name_before_summary_and_props() {
    let (_tmp, vue) = project();
    let names = |p| -> Vec<String> {
        list(&vue, Some(p))
            .items
            .into_iter()
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(names("card"), ["ACard"]);
    assert_eq!(names("panel|slides"), ["APanel"]);
    assert_eq!(names("tone|button"), ["AButton", "ACard"]);
    assert!(
        vue.list(&ComponentsArgs {
            pattern: Some("(".into()),
            ..Default::default()
        })
        .is_err()
    );
    let lib = vue
        .list(&ComponentsArgs {
            library: Some("blocks".into()),
            ..ComponentsArgs::default()
        })
        .unwrap();
    assert_eq!(lib.total, 2);
}

#[test]
fn script_setup_api() {
    let (_tmp, vue) = project();
    let d = detail(&vue, "a-button");
    let p = |n: &str| d.props.iter().find(|p| p.name == n).unwrap().clone();
    let size = p("size");
    assert_eq!(size.ty.as_deref(), Some("'sm' | 'md'"));
    assert_eq!(
        (size.required, size.default.as_deref()),
        (false, Some("'sm'"))
    );
    assert_eq!(size.doc.as_deref(), Some("Visual size"));
    assert!(p("label").required);
    assert_eq!(p("icon").ty.as_deref(), Some("IconName"));
    assert_eq!(p("loading").doc.as_deref(), Some("Shown while waiting"));
    let emits: Vec<_> = d
        .emits
        .iter()
        .map(|e| (e.name.as_str(), e.payload.as_deref()))
        .collect();
    assert_eq!(
        emits,
        [("press", Some("event: MouseEvent")), ("hover", None)]
    );
    assert_eq!(d.emits[0].doc.as_deref(), Some("Clicked and not disabled"));
    let slots: Vec<_> = d
        .slots
        .iter()
        .map(|s| (s.name.as_str(), s.props.as_deref()))
        .collect();
    assert_eq!(
        slots,
        [("default", Some("{ size: string }")), ("prefix", None)]
    );
    assert_eq!(d.models[0].name, "open");
    assert_eq!(d.models[0].default.as_deref(), Some("false"));
    assert_eq!(d.expose, ["focus", "blur"]);
    assert!(d.unresolved.is_empty(), "{:?}", d.unresolved);
}

#[test]
fn options_api_follows_a_relative_import() {
    let (_tmp, vue) = project();
    let d = detail(&vue, "ACard");
    let props: Vec<_> = d
        .props
        .iter()
        .map(|p| {
            (
                p.name.as_str(),
                p.ty.as_deref(),
                p.required,
                p.default.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        props,
        [
            ("tone", Some("'info' | 'warn'"), false, Some("'info'")),
            ("title", Some("string"), true, None),
            ("items", Some("string[]"), false, Some("[]")),
            ("flat", Some("boolean"), false, None),
        ]
    );
    assert_eq!(d.props[0].doc.as_deref(), Some("Card tone"));
    let emits: Vec<_> = d.emits.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(emits, ["close", "open"]);
    let slots: Vec<_> = d
        .slots
        .iter()
        .map(|s| (s.name.as_str(), s.props.as_deref()))
        .collect();
    assert_eq!(slots, [("title", Some("level")), ("default", None)]);
    assert_eq!(d.examples[0].file, "apps/one/src/Page.vue");
}

#[test]
fn a_package_type_is_reported_unresolved() {
    let (_tmp, vue) = project();
    let d = detail(&vue, "AField");
    assert!(d.props.is_empty());
    assert_eq!(d.unresolved, ["type FieldProps from 'forms-pkg'"]);
}

#[test]
fn examples_prefer_new_props_and_other_files() {
    let (_tmp, vue) = project();
    let d = detail(&vue, "AButton");
    assert_eq!(d.uses, 4);
    let ex: Vec<_> = d
        .examples
        .iter()
        .map(|e| (e.file.as_str(), e.line))
        .collect();
    assert_eq!(
        ex,
        [
            ("apps/one/src/Page.vue", 4),
            ("apps/one/src/Page.vue", 6),
            ("apps/two/src/Other.vue", 1)
        ]
    );
    let all = vue
        .uses(&WhereArgs {
            component: "AButton".into(),
            page: PageArgs::default(),
        })
        .unwrap();
    assert_eq!(all.total, 4);
}

#[test]
fn unknown_component_lists_close_names() {
    let (_tmp, vue) = project();
    let page = vue
        .detail(ComponentArgs {
            names: OneOrMany::One("Button".into()),
        })
        .unwrap();
    assert_eq!(
        page.errors.unwrap(),
        ["no component `Button`; close: AButton"]
    );
}

#[test]
fn check_finds_raw_ui_and_skips_comments_variants_and_slots() {
    let (_tmp, vue) = project();
    let found: Vec<_> = check(&vue, "apps/one/src/Page.vue")
        .into_iter()
        .map(|v| (v.line, v.rule, v.text, v.suggest))
        .collect();
    let rules: Vec<_> = found
        .iter()
        .map(|(l, r, t, _)| (*l, *r, t.as_str()))
        .collect();
    assert_eq!(
        rules,
        [
            (3, Rule::Arbitrary, "w-[320px]"),
            (3, Rule::Arbitrary, "md:bg-[#fff]"),
            (8, Rule::Native, "<button class=\"x\">"),
            (10, Rule::Native, "<input v-model=\"q\" />"),
            (12, Rule::InlineStyle, ":style=\"{ color: '#123456' }\""),
            (
                12,
                Rule::Hex,
                "<div :style=\"{ color: '#123456' }\" style=\"width: 10px\" />"
            ),
            (13, Rule::InlineStyle, "style=\"border-radius: 4px\""),
            (23, Rule::Hex, "const color = '#ff00aa'"),
            (27, Rule::Hex, ".x { color: #fafafa; }"),
        ]
    );
    assert_eq!(
        found[2].3.as_deref(),
        Some("AButton: import { AButton } from '@acme/ui'")
    );
    assert_eq!(
        found[3].3.as_deref(),
        Some("AField: import { AField } from '@acme/ui'")
    );
    let only_hex = vue
        .violations(CheckArgs {
            paths: Some(OneOrMany::One("apps".into())),
            rules: Some(vec![Rule::Hex]),
            ..CheckArgs::default()
        })
        .unwrap();
    // With `arbitrary` off, the color inside `bg-[#fff]` counts as a hex.
    assert_eq!(only_hex.total, 4);
}

#[test]
fn check_defaults_to_apps_and_reads_scripts() {
    let (tmp, vue) = project();
    write(
        tmp.path(),
        &[(
            "apps/two/src/theme.ts",
            "export const c = 'text-[13px]' // #fff\n",
        )],
    );
    let all = vue.violations(CheckArgs::default()).unwrap();
    assert!(
        all.items
            .iter()
            .any(|v| v.file == "apps/two/src/theme.ts" && v.rule == Rule::Arbitrary)
    );
    assert!(
        !all.items
            .iter()
            .any(|v| v.file == "apps/two/src/theme.ts" && v.rule == Rule::Hex)
    );
}

#[test]
fn a_changed_file_is_parsed_again() {
    let (tmp, vue) = project();
    assert_eq!(detail(&vue, "ACard").props.len(), 4);
    let props = tmp.path().join("ui/blocks/props.ts");
    std::fs::write(
        &props,
        CARD_PROPS.replace("  items:", "  extra: Number,\n  items:"),
    )
    .unwrap();
    // Same-second writes on coarse clocks: the size changes too.
    assert_eq!(detail(&vue, "ACard").props.len(), 5);
}

#[test]
fn the_deny_list_hides_components_and_paths() {
    let (tmp, _) = project();
    let options: Options = toml::from_str(CONFIG).unwrap();
    let root = Root::new(tmp.path())
        .unwrap()
        .with_deny(&["ui/blocks/panel/", "apps/one/"])
        .unwrap();
    let vue = Vue::new(root, &options).unwrap();
    assert!(!list(&vue, None).items.iter().any(|c| c.name == "APanel"));
    assert_eq!(list(&vue, Some("^AButton$")).items[0].uses, 1);
    let err = vue
        .violations(CheckArgs {
            paths: Some(OneOrMany::One("apps/one/src/Page.vue".into())),
            ..CheckArgs::default()
        })
        .unwrap_err();
    assert!(err.contains("deny list"), "{err}");
    assert!(
        vue.violations(CheckArgs {
            paths: Some(OneOrMany::One("../".into())),
            ..CheckArgs::default()
        })
        .is_err()
    );
}

#[test]
fn options_are_validated() {
    let tmp = tempfile::tempdir().unwrap();
    let bad: Options = toml::from_str("libraries = []\nnope = 1").unwrap();
    assert!(Vue::new(Root::new(tmp.path()).unwrap(), &bad).is_err());
    let bad: Options = toml::from_str("check = [\"colors\"]").unwrap();
    assert!(Vue::new(Root::new(tmp.path()).unwrap(), &bad).is_err());
    let none = vue(tmp.path(), "");
    assert!(
        none.list(&ComponentsArgs::default())
            .unwrap_err()
            .contains("libraries")
    );
}

#[test]
fn library_and_app_paths_must_stay_inside_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("ui")).unwrap();
    for config in [
        "libraries = [{ dir = \"/\", import = \"x\" }]",
        "libraries = [{ dir = \"../../..\", import = \"x\" }]",
        "libraries = [{ dir = \"ui/../../etc\", import = \"x\" }]",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = [\"../*\"]",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = [\"/tmp/*/src\"]",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = [\"apps/*/../../..\"]",
        // a glob may not climb at all: `**` can be zero levels
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = [\"apps/*/../src\"]",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = [\"**/../x\"]",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = ['apps\\*\\..\\src']",
        "libraries = [{ dir = \"ui\", import = \"x\" }]\napps = ['C:\\x\\*']",
    ] {
        let options: Options = toml::from_str(config).unwrap();
        let err = Vue::new(Root::new(tmp.path()).unwrap(), &options)
            .err()
            .unwrap_or_else(|| panic!("accepted: {config}"));
        assert!(err.contains("inside the project"), "{err}");
    }
    // Climbing back down stays inside.
    vue(
        tmp.path(),
        "libraries = [{ dir = \"./ui/../ui\", import = \"x\" }]\napps = [\"apps/*/src\"]",
    );
}

#[test]
fn imports_split_over_lines_and_kebab_tags_are_uses() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        &[
            ("ui/MyBtn.vue", "<template><button/></template>\n"),
            (
                "app/A.vue",
                "<template><my-btn /></template>\n<script setup>\nimport myBtn\nfrom\n'@x/ui/MyBtn.vue'\n</script>\n",
            ),
            (
                "app/B.vue",
                "<template><MyBtn /></template>\n<script setup>\nimport {\n  MyBtn\n}\nfrom '@x/ui'\n</script>\n",
            ),
            (
                "app/C.vue",
                "<template><b-tn /></template>\n<script setup>\nimport {\n  MyBtn\n  as bTn,\n}from\"@x/ui\"\n</script>\n",
            ),
        ],
    );
    let vue = vue(
        tmp.path(),
        "libraries = [{ dir = \"ui\", import = \"@x/ui\" }]\napps = [\"app\"]",
    );
    let page = list(&vue, None);
    assert_eq!(page.items[0].name, "MyBtn");
    assert_eq!(page.items[0].uses, 3, "{:?}", page.errors);
}

#[test]
fn blocks_nest_templates_and_blanking_keeps_lines() {
    let src = "<!-- top -->\n<template>\n  <template #a><b/></template>\n</template>\n<script setup lang=\"ts\">\nx\n</script>\n<style scoped>\n.a{}\n</style>\n";
    let blocks = sfc::blocks(src);
    assert_eq!(blocks.len(), 3);
    assert!(
        blocks[0].content.contains("</template>")
            && blocks[0].content.trim_end().ends_with("</template>")
    );
    assert!(blocks[1].is_setup() && blocks[1].lang() == "ts");
    let js = "a // c\nb = 'x // y' /* z\nw */ c\nurl = https://x\n";
    let clean = sfc::strip_js_comments(js, true);
    assert_eq!(
        clean,
        "a     \nb = 'x // y'     \n     c\nurl = https://x\n"
    );
    assert_eq!(sfc::strip_html_comments("a<!--\nb-->c"), "a    \n    c");
}

#[test]
fn hex_colors_need_3_4_6_or_8_digits() {
    let found: Vec<_> =
        check::hex_colors("#fff #abcd #12345 #a1b2c3 #a1b2c3d4 #fffg x#fff &#123; this.#abc #ff-x")
            .into_iter()
            .map(|(at, len)| at..at + len)
            .collect();
    assert_eq!(found, [0..4, 5..10, 18..25, 26..35]);
}

#[test]
fn tags_and_attribute_keys() {
    let tags = template::tags(
        "<x-y :icon-left=\"a > b\" @click.stop=\"f\" v-model:open=\"o\" aria-label=x />a < b <Z>",
    );
    assert_eq!(tags.len(), 2);
    let keys: Vec<_> = tags[0].attrs.iter().map(template::Attr::key).collect();
    assert_eq!(keys, ["iconLeft", "@click", "v-model:open", "aria-label"]);
    assert_eq!(template::pascal(tags[0].name), "XY");
}

/// Manual run on a real project (prints timings and samples):
/// `OT_VUE_ROOT=<dir> OT_VUE_CONFIG='<[ext.vue] body>' [OT_VUE_MATCH=…] [OT_VUE_NAMES=A,B]
/// [OT_VUE_CHECK=<path>] cargo test --release -p ot-vue real -- --ignored --nocapture`.
#[test]
#[ignore = "needs OT_VUE_ROOT and OT_VUE_CONFIG"]
fn real() {
    let env = |k| std::env::var(k).ok();
    let vue = vue(
        Path::new(&env("OT_VUE_ROOT").unwrap()),
        &env("OT_VUE_CONFIG").unwrap(),
    );
    let t = std::time::Instant::now();
    let page = vue
        .list(&ComponentsArgs {
            pattern: env("OT_VUE_MATCH"),
            ..ComponentsArgs::default()
        })
        .unwrap();
    eprintln!(
        "components (cold): {:?}, total {}, errors {:?}",
        t.elapsed(),
        page.total,
        page.errors
    );
    let t = std::time::Instant::now();
    let again = vue.list(&ComponentsArgs::default()).unwrap();
    eprintln!(
        "components (warm): {:?}, total {}",
        t.elapsed(),
        again.total
    );
    for c in page.items.iter().take(5) {
        eprintln!("{}", serde_json::to_string(c).unwrap());
    }
    if let Some(names) = env("OT_VUE_NAMES") {
        let names = OneOrMany::Many(names.split(',').map(str::to_owned).collect());
        let d = vue.detail(ComponentArgs { names }).unwrap();
        eprintln!("{}", serde_json::to_string_pretty(&d).unwrap());
    }
    if let Some(path) = env("OT_VUE_CHECK") {
        let t = std::time::Instant::now();
        let v = vue
            .violations(CheckArgs {
                paths: Some(OneOrMany::One(path)),
                page: PageArgs {
                    offset: None,
                    limit: Some(0),
                },
                ..CheckArgs::default()
            })
            .unwrap();
        let mut by_rule = std::collections::BTreeMap::new();
        for x in &v.items {
            *by_rule.entry(format!("{:?}", x.rule)).or_insert(0) += 1;
        }
        eprintln!("check: {:?}, total {}, {by_rule:?}", t.elapsed(), v.total);
        for x in v.items.iter().take(12) {
            eprintln!("{}", serde_json::to_string(x).unwrap());
        }
    }
}

#[test]
fn app_globs_accept_backslashes() {
    let tmp = tempfile::tempdir().unwrap();
    for d in ["ui", "apps/a/src", "apps/b/src", "apps/c/lib"] {
        std::fs::create_dir_all(tmp.path().join(d)).unwrap();
    }
    let dirs = |apps: &str| {
        let v = vue(
            tmp.path(),
            &format!("libraries = [{{ dir = \"ui\", import = \"x\" }}]\napps = [{apps}]"),
        );
        let mut errors = Vec::new();
        let found: Vec<String> = v
            .index
            .app_dirs(&mut errors)
            .iter()
            .map(|d| v.index.root.display(d))
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
        found
    };
    let slash = dirs(r#""apps/*/src""#);
    assert_eq!(slash, ["apps/a/src", "apps/b/src"]);
    assert_eq!(dirs(r"'apps\*\src'"), slash);
    assert_eq!(dirs(r"'apps\a\src\'"), ["apps/a/src"]);
}
