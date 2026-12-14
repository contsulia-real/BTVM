use std::fs;
use std::path::Path;

use crate::manifest::validate_package_name;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TemplateInfo {
    pub name: &'static str,
    pub description: &'static str,
}

const TEMPLATES: &[TemplateInfo] = &[
    TemplateInfo {
        name: "bin",
        description: "Executable Tril binary package with `src/main.tril`",
    },
    TemplateInfo {
        name: "lib",
        description: "Static `.tlib` library package (`kind = \"lib\"`) with `src/lib.tril` and tests",
    },
    TemplateInfo {
        name: "dyna",
        description: "Runtime `.dyna` DLL (`kind = \"dyna\"`) with implicit dynamic linking test",
    },
    TemplateInfo {
        name: "workspace",
        description: "Multi-package workspace (`core_lib` `.tlib` + `app` binary)",
    },
    TemplateInfo {
        name: "dyna-app",
        description: "Workspace combining a `.dyna` DLL (`plugin`) and a binary consuming it (`host_app`)",
    },
    TemplateInfo {
        name: "parallel",
        description: "Multi-controller concurrent binary using `std.parallel.Scope` and `AtomicI27`",
    },
    TemplateInfo {
        name: "gui",
        description: "Declarative Material Design 3 Expressive GUI app using official `btvm_ui` `.dyna` library",
    },
];

pub fn list_templates() -> &'static [TemplateInfo] {
    TEMPLATES
}

fn infer_pkg_name(dir: &Path, explicit_name: Option<&str>) -> Result<String, String> {
    let raw = match explicit_name {
        Some(n) => n.to_string(),
        None => dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("cannot infer package name from '{}'", dir.display()))?
            .replace('-', "_"),
    };
    validate_package_name(&raw)?;
    Ok(raw)
}

fn ensure_target_ready(dir: &Path, create_dir: bool) -> Result<(), String> {
    if create_dir {
        if dir.exists() {
            return Err(format!("destination '{}' already exists", dir.display()));
        }
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create '{}': {e}", dir.display()))?;
    }
    let manifest_path = dir.join("trit.toml");
    if manifest_path.exists() {
        return Err(format!("'{}' already exists", manifest_path.display()));
    }
    Ok(())
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

/// Scaffolds a project or workspace from one of the built-in templates.
pub fn create_from_template(
    template_name: &str,
    dir: &Path,
    explicit_name: Option<&str>,
    create_dir: bool,
) -> Result<(), String> {
    if !TEMPLATES.iter().any(|t| t.name == template_name) {
        let names: Vec<&str> = TEMPLATES.iter().map(|t| t.name).collect();
        return Err(format!(
            "unknown template '{template_name}' (available: {})",
            names.join(", ")
        ));
    }
    let pkg_name = infer_pkg_name(dir, explicit_name)?;
    ensure_target_ready(dir, create_dir)?;

    match template_name {
        "bin" => {
            write_file(
                &dir.join("trit.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\n"
                ),
            )?;
            write_file(
                &dir.join("src").join("main.tril"),
                "use std.io.println\n\nfunc main() -> i27 {\n    println(\"Hello from Tril!\")\n    return 0\n}\n",
            )?;
        }
        "lib" => {
            write_file(
                &dir.join("trit.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nkind = \"lib\"\n\n[dependencies]\n"
                ),
            )?;
            write_file(
                &dir.join("src").join("lib.tril"),
                r#"pub struct Pair {
    pub val a: i27
    pub val b: i27

    pub func sum(self) -> i27 {
        return self.a + self.b
    }
}

pub func sum2(a: i27, b: i27) -> i27 {
    return a + b
}

pub func identity<T>(x: T) -> T {
    return x
}
"#,
            )?;
            write_file(
                &dir.join("tests").join("basic.tril"),
                &format!(
                    "use {pkg_name}.sum2\n\nfunc main() -> i27 {{\n    if sum2(2, 3) != 5 {{ return 1 }}\n    if sum2(-4, 9) != 5 {{ return 2 }}\n    return 0\n}}\n"
                ),
            )?;
        }
        "dyna" => {
            write_file(
                &dir.join("trit.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nkind = \"dyna\"\n\n[dependencies]\n"
                ),
            )?;
            write_file(
                &dir.join("src").join("lib.tril"),
                r#"pub var BIAS: i27 = 10

pub struct Scaler {
    factor: i27

    pub func new(factor: i27) -> Scaler {
        return Scaler { factor: factor }
    }

    pub func apply(self, x: i27) -> i27 {
        return x * self.factor + BIAS
    }
}

pub func api_version() -> i27 {
    return 1
}

pub func combine(a: i27, b: i27) -> i27 {
    return a * b + BIAS
}
"#,
            )?;
            write_file(
                &dir.join("tests").join("plugin_test.tril"),
                &format!(
                    "use {pkg_name}.{{Scaler, api_version, combine}}\n\nfunc main() -> i27 {{\n    if api_version() != 1 {{ return 1 }}\n    if combine(3, 4) != 22 {{ return 2 }}\n    val s = Scaler.new(5)\n    if s.apply(4) != 30 {{ return 3 }}\n    return 0\n}}\n"
                ),
            )?;
        }
        "workspace" => {
            write_file(
                &dir.join("trit.toml"),
                "[workspace]\nmembers = [\"core_lib\", \"app\"]\n",
            )?;
            let core_dir = dir.join("core_lib");
            write_file(
                &core_dir.join("trit.toml"),
                "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nkind = \"lib\"\n\n[dependencies]\n",
            )?;
            write_file(
                &core_dir.join("src").join("lib.tril"),
                "pub val BASE_OFFSET: i27 = 100\n\npub func weighted_sum(a: i27, b: i27) -> i27 {\n    return a * 10 + b + BASE_OFFSET\n}\n",
            )?;
            write_file(
                &core_dir.join("tests").join("core_test.tril"),
                "use core_lib.weighted_sum\n\nfunc main() -> i27 {\n    if weighted_sum(2, 3) != 123 { return 1 }\n    return 0\n}\n",
            )?;
            let app_dir = dir.join("app");
            write_file(
                &app_dir.join("trit.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
            )?;
            write_file(
                &app_dir.join("src").join("main.tril"),
                "use std.io.println\nuse core_lib\n\nfunc main() -> i27 {\n    val v = core_lib.weighted_sum(2, 3)\n    println(\"weighted=${v}\")\n    return 0\n}\n",
            )?;
            write_file(
                &app_dir.join("tests").join("app_test.tril"),
                "use core_lib.weighted_sum\n\nfunc main() -> i27 {\n    if weighted_sum(1, 5) != 115 { return 1 }\n    return 0\n}\n",
            )?;
        }
        "dyna-app" => {
            write_file(
                &dir.join("trit.toml"),
                "[workspace]\nmembers = [\"plugin\", \"host_app\"]\n",
            )?;
            let plugin_dir = dir.join("plugin");
            write_file(
                &plugin_dir.join("trit.toml"),
                "[package]\nname = \"plugin\"\nversion = \"0.1.0\"\nkind = \"dyna\"\n\n[dependencies]\n",
            )?;
            write_file(
                &plugin_dir.join("src").join("lib.tril"),
                "var SCALE: i27 = 5\n\npub func compute(x: i27, y: i27) -> i27 {\n    return (x + y) * SCALE\n}\n",
            )?;
            let host_dir = dir.join("host_app");
            write_file(
                &host_dir.join("trit.toml"),
                "[package]\nname = \"host_app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\nplugin = { path = \"../plugin\" }\n",
            )?;
            write_file(
                &host_dir.join("src").join("main.tril"),
                "use std.io.println\nuse plugin.compute\n\nfunc main() -> i27 {\n    val out = compute(3, 4)\n    println(\"plugin=${out}\")\n    return 0\n}\n",
            )?;
            write_file(
                &host_dir.join("tests").join("host_test.tril"),
                "use plugin.compute\n\nfunc main() -> i27 {\n    if compute(2, 6) != 40 { return 1 }\n    return 0\n}\n",
            )?;
        }
        "parallel" => {
            write_file(
                &dir.join("trit.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\n"
                ),
            )?;
            write_file(
                &dir.join("src").join("main.tril"),
                r#"use std.io.println
use std.parallel.{AtomicI27, JoinOutcome, Scope, Task}

struct Worker {
    delta: i27
    acc: var ptr<AtomicI27>
}

extend Worker: Task {
    func run(var self) -> i27 {
        unsafe { (*self.acc).fetch_add(self.delta) }
        return self.delta
    }
}

func main() -> Result<i27, Error> {
    var acc = AtomicI27.new(0)
    val acc_ptr = unsafe { var_ptr_of(acc) }
    var w1 = Worker { delta: 10, acc: acc_ptr }
    var w2 = Worker { delta: 32, acc: acc_ptr }
    var scope = Scope.new()
    scope.spawn(w1 as var Task)?
    scope.spawn(w2 as var Task)?
    val outcomes = scope.join_all()?
    for outcome in outcomes {
        match outcome {
            JoinOutcome.Completed(_) -> {}
            JoinOutcome.Faulted -> { return Ok(1) }
        }
    }
    val total = acc.load()
    println("total=${total}")
    return Ok(0)
}
"#,
            )?;
            write_file(
                &dir.join("tests").join("parallel_test.tril"),
                r#"use std.parallel.{AtomicI27, JoinOutcome, Scope, Task}

struct AddTask {
    delta: i27
    sum: var ptr<AtomicI27>
}

extend AddTask: Task {
    func run(var self) -> i27 {
        unsafe { (*self.sum).fetch_add(self.delta) }
        return self.delta
    }
}

func main() -> Result<i27, Error> {
    var sum = AtomicI27.new(0)
    val p = unsafe { var_ptr_of(sum) }
    var a = AddTask { delta: 15, sum: p }
    var b = AddTask { delta: 27, sum: p }
    var s = Scope.new()
    s.spawn(a as var Task)?
    s.spawn(b as var Task)?
    val outcomes = s.join_all()?
    for outcome in outcomes {
        match outcome {
            JoinOutcome.Completed(_) -> {}
            JoinOutcome.Faulted -> { return Ok(2) }
        }
    }
    if sum.load() != 42 { return Ok(1) }
    return Ok(0)
}
"#,
            )?;
        }
        "gui" => {
            write_file(
                &dir.join("trit.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\nbtvm_ui = \"^0.1.0\"\n\n[permissions]\ngui = [\"window\"]\n"
                ),
            )?;
            write_file(
                &dir.join("src").join("main.tril"),
                &format!(
                    r#"use std.io.println
use std.sys
use btvm_ui.{{
    AppConfig, Button, Card, Column, IconName, Row, Text, ThemeMode, Toggle, UiApp, UiContext,
    UiEvent, Widget, run,
}}

struct CounterApp {{
    var count: i27
    var dark_mode: bool
}}

extend CounterApp: UiApp {{
    func title(self) -> string {{
        return "{pkg_name}"
    }}

    func theme_mode(self) -> ThemeMode {{
        if self.dark_mode {{
            return ThemeMode.Dark
        }}
        return ThemeMode.Light
    }}

    func view(self, ctx: UiContext) -> Widget {{
        return (Column.new()
            .pad(24)
            .gap(16)
            .child(Text.headline_md("{pkg_name}"))
            .child(
                Card.elevated()
                    .pad(20)
                    .gap(14)
                    .child(Text.title_lg("Clicks: ${{self.count}}"))
                    .child(
                        Row.new()
                            .gap(12)
                            .child(Button.with_icon(IconName.Plus, "Increment").key("inc_btn").on_click("inc"))
                            .child(Button.secondary("Reset").key("rst_btn").on_click("reset"))
                    )
                    .child(Toggle.with_label("Dark Mode", self.dark_mode, "theme_tog").key("theme_tog"))
            ))
    }}

    func on_event(var self, move ev: UiEvent, var ctx: UiContext) -> unit {{
        match move ev {{
            UiEvent.Click(act) -> {{
                if act == "inc" {{
                    self.count += 1
                    ctx.push_toast("Count: ${{self.count}}", 0)
                }} else if act == "reset" {{
                    self.count = 0
                    ctx.push_toast("Counter reset", 1)
                }}
            }}
            UiEvent.Toggle(act, v) -> {{
                if act == "theme_tog" {{
                    self.dark_mode = v
                }}
            }}
            _ -> {{}}
        }}
    }}
}}

func main() -> Result<i27, Error> {{
    var app = CounterApp {{ count: 0, dark_mode: false }}
    var ui_app = app as var UiApp
    match run(ui_app, AppConfig.default(680, 440)) {{
        Ok(code) -> {{ return Ok(code) }}
        Err(err) -> {{
            if err.code == sys.ENOSYS {{
                println("GUI host unavailable (run without --no-gui on a desktop display)")
                return Ok(0)
            }}
            println("failed to open GUI window (code=${{err.code}})")
            return Ok(1)
        }}
    }}
}}
"#
                ),
            )?;
            write_file(
                &dir.join("tests").join("gui_test.tril"),
                &format!(
                    r#"use std.sys
use btvm_ui.{{
    Button, ChromeConfig, Column, RawEvent, Text, ThemePalette, UiEvent, UiRuntime,
}}

func main() -> i27 {{
    var rt = UiRuntime.new(0, 680, 440, true)
    val view = (Column.new()
        .pad(24)
        .gap(16)
        .child(Text.headline_md("{pkg_name}"))
        .child(Button.primary("Increment").key("inc_btn").on_click("inc")))
    rt.layout_and_render(move view, "{pkg_name}", ChromeConfig.default(), ThemePalette.light(), 0)
    if rt.arena.len() < 3 or rt.dl.count() < 4 {{
        return 1
    }}

    var bx: i27 = 0
    var by: i27 = 0
    var i: i27 = 0
    while i < rt.arena.nodes.len() {{
        if rt.arena.nodes[i].widget.action_id == "inc" {{
            val r = rt.arena.nodes[i].rect
            bx = r.x + r.w / 2
            by = r.y + r.h / 2
        }}
        i += 1
    }}
    var out: list<UiEvent> = list<UiEvent>.new()
    val down = RawEvent {{ kind: sys.GUI_EV_POINTER_BUTTON, p0: 0, p1: 1, p2: bx, p3: by, p4: 0, p5: 0, timestamp_ms: 10 }}
    val up = RawEvent {{ kind: sys.GUI_EV_POINTER_BUTTON, p0: 0, p1: 0, p2: bx, p3: by, p4: 0, p5: 0, timestamp_ms: 20 }}
    val _d1 = rt.process_raw_event(down, ChromeConfig.default(), out)
    val _d2 = rt.process_raw_event(up, ChromeConfig.default(), out)
    if out.len() != 1 {{
        return 2
    }}
    return 0
}}
"#
                ),
            )?;
        }
        _ => unreachable!(),
    }

    Ok(())
}
