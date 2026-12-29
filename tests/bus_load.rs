//! Synthetic networks only. No interface, capture or firmware is needed.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use m1_can::load::estimate;
use serde_json::{Value, json};

const BUS: &str = "[[buses]]\nbus = 1\nbitrate_bps = 500_000\n";
const VIRTUAL: &str = r#"
[[virtual_messages]]
device = "Bench"
name = "Pulse"
bus = 1
can_id = 0x7FF
format = "standard"
dlc = 8
rate_hz = 12.5
"#;

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_m1-can"))
        .current_dir(dir)
        .arg("load")
        .arg("--schedule")
        .args(args)
        .output()
        .unwrap()
}

fn report(output: Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn runnable_example_counts_each_bus_and_frame_separately() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = "examples/bus-load.toml";
    let out = report(cli(root, &[path, "--json"]), 0);
    assert_eq!(out["schedule_complete"], true);
    assert_eq!(out["intermission_bits_per_frame"], 3);
    assert_eq!(out["unresolved"], json!([]));
    let first = &out["buses"][0];
    assert_eq!(first["bus"], 1);
    assert_eq!(first["frames_per_second"], 120.0);
    assert_eq!(first["unstuffed_bps"], 13_720.0);
    assert_eq!(first["conservative_bps"], 16_700.0);
    assert_eq!(first["unstuffed_percent"], 2.744);
    assert_eq!(first["conservative_percent"], 3.34);
    let speed = &first["messages"][0];
    assert_eq!(speed["virtual_device"], "Encoder");
    assert_eq!(speed["unstuffed_bits"], 111);
    assert_eq!(speed["max_stuff_bits"], 24);
    assert_eq!(speed["conservative_bits"], 135);
    let status = &first["messages"][1];
    assert_eq!(status["format"], "extended");
    assert_eq!(status["rate_hz"], 20.0);
    assert_eq!(status["unstuffed_bits"], 131);
    assert_eq!(status["max_stuff_bits"], 29);
    assert_eq!(status["conservative_bits"], 160);

    let second = &out["buses"][1];
    assert_eq!(second["bitrate_bps"], 250_000);
    assert_eq!(second["messages"][0]["can_id"], speed["can_id"]);
    assert_eq!(second["unstuffed_bps"], 470.0);
    assert_eq!(second["conservative_bps"], 550.0);
    assert_eq!(second["unstuffed_percent"], 0.188);
    assert_eq!(second["conservative_percent"], 0.22);

    let text = cli(root, &[path]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    for expected in [
        "intermission",
        "Unstuffed",
        "Conservative",
        "3.340%",
        "Clock.Heartbeat",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn all_classic_dlcs_include_intermission_and_bound_only_the_stuffable_bits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("load.toml");
    for (format, base, bound) in [("standard", 47, 55), ("extended", 67, 80)] {
        for dlc in 0..=8 {
            let frame = VIRTUAL
                .replace("standard", format)
                .replace("dlc = 8", &format!("dlc = {dlc}"));
            fs::write(&path, format!("{BUS}{frame}")).unwrap();
            let out = estimate(&path, None).unwrap();
            let msg = &out.buses[0].messages[0];
            assert_eq!(msg.unstuffed_bits, base + 8 * dlc);
            assert_eq!(msg.conservative_bits, bound + 10 * dlc);
            assert_eq!(msg.max_stuff_bits, bound - base + 2 * dlc);
            assert_eq!(msg.rate_hz, 12.5);
        }
    }
}

#[test]
fn distinct_formats_can_share_a_number_and_overload_is_not_a_gate() {
    let dir = tempfile::tempdir().unwrap();
    let extended = VIRTUAL
        .replace("standard", "extended")
        .replace("Pulse", "Reply")
        .replace("rate_hz = 12.5", "period_ms = 0.125");
    let input = format!("{BUS}{extended}{VIRTUAL}");
    fs::write(dir.path().join("load.toml"), input).unwrap();
    let out = report(cli(dir.path(), &["load.toml", "--json"]), 0);
    let bus = &out["buses"][0];
    assert_eq!(bus["messages"][0]["format"], "standard");
    assert_eq!(bus["messages"][1]["rate_hz"], 8000.0);
    assert_eq!(bus["unstuffed_percent"], 209.8775);
    assert_eq!(bus["conservative_percent"], 256.3375);
    fs::write(
        dir.path().join("load.toml"),
        format!("{BUS}{VIRTUAL}{extended}"),
    )
    .unwrap();
    assert_eq!(report(cli(dir.path(), &["load.toml", "--json"]), 0), out);
}

#[test]
fn invalid_schedules_identify_the_file_and_problem() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("load.toml");
    let valid = format!("{BUS}{VIRTUAL}");
    let invalid = [
        (BUS.to_string(), "at least one"),
        (format!("{BUS}{valid}"), "duplicate bitrate"),
        (format!("{valid}{VIRTUAL}"), "count each stream once"),
        (valid.replace("500_000", "0"), "bitrate_bps"),
        (valid.replace("Pulse", " "), "device and name"),
        (valid.replace("0x7FF", "0x800"), "identifier range"),
        (
            valid
                .replace("standard", "extended")
                .replace("0x7FF", "0x20000000"),
            "identifier range",
        ),
        (valid.replace("standard", "fd"), "unknown variant"),
        (valid.replace("dlc = 8", "dlc = 9"), "DLC"),
        (valid.replace("dlc = 8", ""), "dlc"),
        (valid.replace("rate_hz", "rates_hz"), "rates_hz"),
        (valid.replace("rate_hz = 12.5", ""), "exactly one"),
        (format!("{valid}period_ms = 4"), "exactly one"),
        (valid.replace("12.5", "0"), "positive"),
        (valid.replace("12.5", "-1"), "positive"),
        (valid.replace("12.5", "nan"), "finite"),
        (valid.replace("12.5", "inf"), "finite"),
        (valid.replace("12.5", "1e308"), "overflows"),
        (
            valid.replace("12.5", "1e306").replace("500_000", "1"),
            "total utilisation overflows",
        ),
        (valid.replace("rate_hz = 12.5", "period_ms = 0"), "positive"),
        (
            valid.replace("rate_hz = 12.5", "period_ms = -5"),
            "positive",
        ),
        (
            format!("{BUS}[messages]\n\"Sensor.Value\" = {{ rate_hz = 1 }}"),
            "--project",
        ),
    ];
    for (input, expected) in invalid {
        fs::write(&path, &input).unwrap();
        let error = estimate(&path, None).unwrap_err();
        assert!(
            error.contains("load.toml") && error.contains(expected),
            "{input}\n{error}"
        );
    }
    let output = cli(dir.path(), &["load.toml", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("--project")
    );
}

#[test]
fn buses_without_bitrates_preserve_every_unresolved_entry_even_with_repeated_names() {
    let dir = tempfile::tempdir().unwrap();
    let a = VIRTUAL.replace("bus = 1", "bus = 3");
    let b = VIRTUAL.replace("bus = 1", "bus = 2");
    fs::write(
        dir.path().join("load.toml"),
        format!("{BUS}{VIRTUAL}{a}{b}"),
    )
    .unwrap();
    let out = report(cli(dir.path(), &["load.toml", "--json"]), 1);
    assert_eq!(out["schedule_complete"], false);
    assert_eq!(out["buses"][0]["frames_per_second"], 12.5);
    assert_eq!(out["unresolved"][0]["reason"], "no bitrate_bps for bus 2");
    assert_eq!(out["unresolved"][1]["reason"], "no bitrate_bps for bus 3");
}

const PROJECT: &str = r#"<Project>
  <Component Classname="BuiltIn.GroupCompound" Name="Root"/>
  <Component Classname="BuiltIn.Parameter" Name="Root.Bench Bus">
    <Props Type="s32" Security="Calibration"/>
  </Component>
  <Component Classname="BuiltIn.CAN.DBCRoot" Name="DBC"/>
  <Component Classname="BuiltIn.CAN.DBC" Name="DBC.Sensor"/>
</Project>"#;

const DBC: &str = r#"<DBC><ComponentStream><List>
  <Component Classname="BuiltIn.CAN.DBC" Name="Sensor"/>
  <Component Classname="BuiltIn.CAN.Message" Name="Sensor.Value">
    <Props CANId="10E" IdType="Extended" DLC="3" Transmit="RX"/>
  </Component>
  <Component Classname="BuiltIn.CAN.Message" Name="Sensor.Diagnostic">
    <Props CANId="112" DLC="8" Transmit="TX"/>
  </Component>
</List></ComponentStream></DBC>"#;

const SCHEDULE: &str = "[messages]\n\"Sensor.Value\" = { period_ms = 2.5 }\n";
const PROJECT_ARGS: &[&str] = &["load.toml", "--project", "Project.m1prj", "--json"];

fn project(init: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, contents) in [
        ("Project.m1prj", PROJECT),
        ("Sensor.m1dbc", DBC),
        ("Init.m1scr", init),
    ] {
        fs::write(dir.path().join(name), contents).unwrap();
    }
    fs::write(
        dir.path().join("load.toml"),
        format!("{BUS}{SCHEDULE}{VIRTUAL}"),
    )
    .unwrap();
    dir
}

#[test]
fn project_uses_exact_dbc_layout_and_calibration_alongside_virtual_traffic() {
    let dir = project("DBC.Sensor.Init(Bench Bus);");
    let calibration = r#"<Configuration><Group Name="">
      <Parameter Name="Bench Bus"><Cell Type="s32">1</Cell></Parameter>
    </Group></Configuration>"#;
    fs::write(dir.path().join("parameters.m1cfg"), calibration).unwrap();

    let out = report(cli(dir.path(), PROJECT_ARGS), 0);
    assert_eq!(
        out["unscheduled_project_messages"],
        json!(["Sensor.Diagnostic"])
    );
    let bus = &out["buses"][0];
    assert_eq!(bus["frames_per_second"], 412.5);
    assert_eq!(bus["unstuffed_bps"], 37_787.5);
    assert_eq!(bus["conservative_bps"], 45_687.5);
    let msg = &bus["messages"][0];
    assert_eq!(msg["name"], "Sensor.Value");
    assert!(msg.get("virtual_device").is_none());
    assert_eq!(msg["bus_calibrated"], true);
    assert_eq!(msg["can_id"], 0x10E);
    assert_eq!(msg["format"], "extended");
    assert_eq!(msg["dlc"], 3);
    assert_eq!(msg["rate_hz"], 400.0);
    let text = cli(dir.path(), &PROJECT_ARGS[..3]);
    assert!(String::from_utf8(text.stdout).unwrap().contains("retune"));

    fs::write(
        dir.path().join("parameters.m1cfg"),
        calibration.replace(">1<", ">2<"),
    )
    .unwrap();
    let changed = report(cli(dir.path(), PROJECT_ARGS), 1);
    assert_eq!(changed["unresolved"][0]["name"], "Sensor.Value");
    assert_eq!(
        changed["unresolved"][0]["reason"],
        "no bitrate_bps for bus 2"
    );
    assert_eq!(changed["buses"][0]["frames_per_second"], 12.5);
}

#[test]
fn unresolved_project_traffic_is_never_assigned_to_a_default_bus() {
    for (init, reason) in [
        ("", "no Init"),
        ("Sensor.Init(Bench Bus);", "unresolved Init bus"),
        ("Sensor.Init(1); DBC.Sensor.Init(2);", "conflicting Init"),
    ] {
        let dir = project(init);
        let schedule =
            format!("{BUS}{SCHEDULE}\"Sensor.Missing\" = {{ rate_hz = 100 }}\n{VIRTUAL}");
        fs::write(dir.path().join("load.toml"), schedule).unwrap();
        let out = report(cli(dir.path(), PROJECT_ARGS), 1);
        assert_eq!(out["schedule_complete"], false);
        assert_eq!(out["buses"][0]["frames_per_second"], 12.5);
        assert_eq!(out["unresolved"][0]["name"], "Sensor.Missing");
        assert_eq!(out["unresolved"][1]["name"], "Sensor.Value");
        assert!(
            out["unresolved"][1]["reason"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{out}"
        );
    }
}

#[test]
fn skipped_init_scripts_keep_an_otherwise_resolved_schedule_incomplete() {
    let dir = project("Sensor.Init(1);");
    fs::write(dir.path().join("Other.m1scr"), "local x = ;").unwrap();
    let out = report(cli(dir.path(), PROJECT_ARGS), 1);
    assert_eq!(out["schedule_complete"], false);
    assert_eq!(out["unresolved"], json!([]));
    assert_eq!(out["skipped_scripts"][0]["script"], "Other.m1scr");
    assert_eq!(out["buses"][0]["frames_per_second"], 412.5);
}

#[test]
fn malformed_databases_and_non_classic_frames_are_hard_errors() {
    let dir = project("DBC.Sensor.Init(1);");
    for (source, expected) in [
        (
            DBC.replace("DLC=\"3\"", "DLC=\"10\""),
            "DLC must be 0..=8, got 10",
        ),
        (DBC.replace("Extended", "Unknown"), "unsupported IdType"),
        ("<DBC>".to_string(), "Sensor.m1dbc"),
    ] {
        fs::write(dir.path().join("Sensor.m1dbc"), source).unwrap();
        let output = cli(dir.path(), PROJECT_ARGS);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
    }
}

fn add_components(dir: &Path, components: &str) {
    let xml = PROJECT.replace("</Project>", &format!("{components}</Project>"));
    fs::write(dir.join("Project.m1prj"), xml).unwrap();
}

fn project_error(dir: &Path, expected: &[&str]) {
    let output = cli(dir, PROJECT_ARGS);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    for part in expected {
        assert!(error.contains(part), "{error}");
    }
}

#[test]
fn a_local_bus_never_inherits_the_shadowed_parameter_value() {
    let dir = project("local Bus = 2; DBC.Sensor.Init(Bus);");
    let dir = dir.path();
    add_components(
        dir,
        r#"
        <Component Classname="BuiltIn.FuncUser" Name="Root.Init" Filename="Init.m1scr"/>
        <Component Classname="BuiltIn.Parameter" Name="Root.Bus"><Props Type="s32"/></Component>"#,
    );
    fs::write(
        dir.join("parameters.m1cfg"),
        r#"<Configuration>
            <Parameter Name="Bus"><Cell Type="s32">1</Cell></Parameter>
        </Configuration>"#,
    )
    .unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "unresolved Init bus 'Bus'");
    assert_eq!(out["buses"][0]["frames_per_second"], 12.5);

    fs::write(
        dir.join("Init.m1scr"),
        "local Bus = 2; DBC.Sensor.Init(Root.Bus);",
    )
    .unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 0);
    assert_eq!(out["buses"][0]["messages"][0]["bus_calibrated"], true);
}

#[test]
fn identical_bus_spellings_are_resolved_in_each_enclosing_group() {
    let dir = project("DBC.Sensor.Init(Bus);");
    let dir = dir.path();
    add_components(
        dir,
        r#"
        <Component Classname="BuiltIn.FuncUser" Name="Root.Left.Init" Filename="Init.m1scr"/>
        <Component Classname="BuiltIn.FuncUser" Name="Root.Right.Init"/>
        <Component Classname="BuiltIn.Constant" Name="Root.Left.Bus"><Props Type="s32" Value="1"/></Component>
        <Component Classname="BuiltIn.Constant" Name="Root.Right.Bus"><Props Type="s32" Value="2"/></Component>"#,
    );
    fs::write(dir.join("Right.Init.m1scr"), "").unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 0);
    assert_eq!(out["buses"][0]["messages"][0]["bus_calibrated"], false);
    fs::write(dir.join("Right.Init.m1scr"), "Sensor.Init(Bus);").unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "conflicting Init calls");
    assert_eq!(out["buses"][0]["frames_per_second"], 12.5);

    // A unique suffix is still insufficient if its owner is out of scope.
    add_components(
        dir,
        r#"
        <Component Classname="BuiltIn.FuncUser" Name="Root.Left.Init" Filename="Init.m1scr"/>
        <Component Classname="BuiltIn.Constant" Name="Root.Right.Bus"><Props Type="s32" Value="1"/></Component>"#,
    );
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "unresolved Init bus 'Bus'");

    add_components(
        dir,
        r#"
        <Component Classname="BuiltIn.FuncUser" Name="Root.Left.Init" Filename="Init.m1scr"/>
        <Component Classname="BuiltIn.Constant" Name="Root.Left.Bus"><Props Value="1"/></Component>
        <Component Classname="BuiltIn.Constant" Name="Root.Left.Bus"><Props Value="2"/></Component>"#,
    );
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "unresolved Init bus 'Bus'");
}

#[test]
fn unowned_scripts_cannot_supply_or_override_a_project_binding() {
    let dir = project("");
    let dir = dir.path();
    add_components(
        dir,
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Start" Filename="Init.m1scr"/>"#,
    );
    // Neither the conventional name nor an arbitrary backup overrides Filename.
    fs::write(dir.join("Start.m1scr"), "local x = ;").unwrap();
    fs::write(dir.join("Backup.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "no Init call found");
    assert_eq!(out["skipped_scripts"], json!([]));
    fs::write(dir.join("Init.m1scr"), "DBC.Sensor.Init(1);").unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 0);
    assert_eq!(out["buses"][0]["frames_per_second"], 412.5);

    fs::create_dir(dir.join("Scripts")).unwrap();
    fs::write(dir.join("Scripts/Init.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    project_error(dir, &["multiple files", "Init.m1scr"]);
    add_components(
        dir,
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Start" Filename="Scripts\Init.m1scr"/>"#,
    );
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(out["unresolved"][0]["reason"], "no bitrate_bps for bus 2");
    fs::remove_file(dir.join("Scripts/Init.m1scr")).unwrap();
    let out = report(cli(dir, PROJECT_ARGS), 1);
    assert_eq!(
        out["skipped_scripts"][0]["reason"],
        "project script not found"
    );
}

#[test]
fn relative_script_paths_keep_the_declared_init_binding() {
    let dir = project("DBC.Sensor.Init(Bus);");
    let root = dir.path();
    let declare = |name: &str| {
        add_components(
            root,
            &format!(
                r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Left.Init" Filename="{name}"/>
                   <Component Classname="BuiltIn.Constant" Name="Root.Left.Bus"><Props Type="s32" Value="1"/></Component>"#
            ),
        );
    };
    for name in ["./Init.m1scr", r".\Init.m1scr", "././INIT.M1SCR"] {
        declare(name);
        let out = report(cli(root, PROJECT_ARGS), 0);
        assert_eq!(out["skipped_scripts"], json!([]));
        assert_eq!(out["buses"][0]["frames_per_second"], 412.5);
    }

    fs::create_dir(root.join("Scripts")).unwrap();
    fs::rename(root.join("Init.m1scr"), root.join("Scripts/Init.m1scr")).unwrap();
    fs::write(root.join("Init.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    declare(r".\Scripts/./Init.m1scr");
    let out = report(cli(root, PROJECT_ARGS), 0);
    assert_eq!(out["buses"][0]["frames_per_second"], 412.5);

    fs::write(root.join("Scripts/Project.m1prj"), PROJECT).unwrap();
    let out = report(cli(root, PROJECT_ARGS), 1);
    assert_eq!(
        out["skipped_scripts"][0]["reason"],
        "project script not found"
    );
}

#[test]
fn duplicate_calibration_names_and_scalar_cells_are_invalid_in_either_order() {
    let dir = project("DBC.Sensor.Init(Bench Bus);");
    let a = r#"<Parameter Name="Bench Bus"><Cell Type="s32">1</Cell></Parameter>"#;
    let b = r#"<Parameter Name="Root.Bench Bus"><Cell Type="s32">2</Cell></Parameter>"#;
    for (params, reason) in [
        (format!("{a}{b}"), "duplicate parameter"),
        (format!("{b}{a}"), "duplicate parameter"),
        (
            a.replace("</Parameter>", "<Cell>2</Cell></Parameter>"),
            "multiple scalar cells",
        ),
    ] {
        fs::write(
            dir.path().join("parameters.m1cfg"),
            format!("<Configuration>{params}</Configuration>"),
        )
        .unwrap();
        project_error(dir.path(), &["parameters.m1cfg", "Root.Bench Bus", reason]);
    }
}

#[test]
fn duplicate_message_properties_cannot_choose_a_dlc_by_document_order() {
    let dir = project("DBC.Sensor.Init(1);");
    let first = r#"<Props CANId="10E" IdType="Extended" DLC="3" Transmit="RX"/>"#;
    let second = first.replace(r#"DLC="3""#, r#"DLC="8""#);
    for props in [format!("{first}{second}"), format!("{second}{first}")] {
        fs::write(dir.path().join("Sensor.m1dbc"), DBC.replace(first, &props)).unwrap();
        project_error(
            dir.path(),
            &["Sensor.m1dbc", "Sensor.Value", "multiple <Props>"],
        );
    }
}

#[test]
fn a_nested_revision_cannot_supply_a_declared_init_script() {
    let dir = project("DBC.Sensor.Init(1);");
    let root = dir.path();
    add_components(
        root,
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Start" Filename="Init.m1scr"/>"#,
    );
    let baseline = report(cli(root, PROJECT_ARGS), 0);
    let nested = root.join("Archive");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("Project.m1prj"), PROJECT).unwrap();
    fs::write(nested.join("Init.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    assert_eq!(report(cli(root, PROJECT_ARGS), 0), baseline);
    fs::write(nested.join("Sensor.m1dbc"), DBC).unwrap();
    assert_eq!(report(cli(root, PROJECT_ARGS), 0), baseline);

    fs::remove_file(root.join("Init.m1scr")).unwrap();
    let out = report(cli(root, PROJECT_ARGS), 1);
    assert_eq!(out["skipped_scripts"][0]["script"], "Init.m1scr");
    assert_eq!(out["unresolved"][0]["reason"], "no Init call found");
}

#[test]
fn nested_projects_and_git_metadata_cannot_supply_a_binding_or_database() {
    let dir = project("DBC.Sensor.Init(1);");
    let baseline = report(cli(dir.path(), PROJECT_ARGS), 0);
    for child in ["Archive", ".git"] {
        let folder = dir.path().join(child);
        fs::create_dir(&folder).unwrap();
        if child == "Archive" {
            fs::write(folder.join("PROJECT.M1PRJ"), PROJECT).unwrap();
        }
        fs::write(folder.join("Sensor.M1DBC"), DBC).unwrap();
        fs::write(folder.join("Init.M1SCR"), "DBC.Sensor.Init(2);").unwrap();
    }
    assert_eq!(report(cli(dir.path(), PROJECT_ARGS), 0), baseline);
}

#[test]
fn a_nested_project_never_inherits_the_outer_bus_calibration() {
    let owner = project("DBC.Sensor.Init(Bench Bus);");
    let root = owner.path();
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    for file in ["Project.m1prj", "Init.m1scr", "Sensor.m1dbc", "load.toml"] {
        fs::copy(root.join(file), nested.join(file)).unwrap();
    }
    let calibration = r#"<Configuration>
      <Parameter Name="Bench Bus"><Cell Type="s32">1</Cell></Parameter>
    </Configuration>"#;
    fs::write(root.join("parameters.m1cfg"), calibration).unwrap();
    assert!(
        !report(cli(&nested, PROJECT_ARGS), 1)["unresolved"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    fs::write(nested.join("backup.m1cfg"), "<invalid").unwrap();
    fs::write(nested.join("PARAMETERS.M1CFG"), calibration).unwrap();
    assert_eq!(report(cli(&nested, PROJECT_ARGS), 0)["buses"][0]["bus"], 1);
}

#[test]
fn a_load_estimate_requires_valid_signal_layouts_even_on_unscheduled_frames() {
    let dir = project("DBC.Sensor.Init(1);");
    for (props, problem) in [
        (
            r#"Type="u16" StartBit="3F" Length="2" Endian="Little""#,
            "exceeds",
        ),
        (
            r#"Type="f32" StartBit="0" Length="10" Endian="Little""#,
            "requires 32 bits",
        ),
        (r#"Type="u16" StartBit="0" Length="0""#, "nonzero"),
    ] {
        let signal = format!(
            r#"<Component Classname="BuiltIn.CAN.Signal" Name="Sensor.Diagnostic.Level">
            <Props {props}/></Component></List>"#
        );
        fs::write(
            dir.path().join("Sensor.m1dbc"),
            DBC.replace("</List>", &signal),
        )
        .unwrap();
        project_error(
            dir.path(),
            &["Sensor.m1dbc", "Sensor.Diagnostic.Level", problem],
        );
    }
}

#[test]
fn mixed_case_script_spelling_preserves_the_declared_owner() {
    let dir = project("DBC.Sensor.Init(1);");
    let root = dir.path();
    add_components(
        root,
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Start" Filename="Init.m1scr"/>"#,
    );
    fs::rename(root.join("Init.m1scr"), root.join("INIT.M1SCR")).unwrap();
    let out = report(cli(root, PROJECT_ARGS), 0);
    assert_eq!(out["skipped_scripts"], json!([]));
    fs::create_dir(root.join("Scripts")).unwrap();
    fs::write(root.join("Scripts/init.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    project_error(root, &["multiple files", "Init.m1scr"]);
}

#[test]
fn exact_script_names_win_before_case_insensitive_fallback() {
    let dir = project("DBC.Sensor.Init(1);");
    let root = dir.path();
    let first =
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.One" Filename="Init.m1scr"/>"#;
    let second =
        r#"<Component Classname="BuiltIn.FuncUser" Name="Root.Two" Filename="init.m1scr"/>"#;
    let scripts = root.join("Scripts");
    fs::create_dir(&scripts).unwrap();
    fs::write(scripts.join("init.m1scr"), "DBC.Sensor.Init(2);").unwrap();
    add_components(root, first);
    let exact = report(cli(root, PROJECT_ARGS), 0);
    assert_eq!(exact["buses"][0]["frames_per_second"], 412.5);

    add_components(root, &format!("{first}{second}"));
    let separate = report(cli(root, PROJECT_ARGS), 1);
    assert_eq!(separate["skipped_scripts"], json!([]));
    assert_eq!(
        separate["unresolved"][0]["reason"],
        "conflicting Init calls"
    );

    fs::remove_file(scripts.join("init.m1scr")).unwrap();
    let absent = report(cli(root, PROJECT_ARGS), 1);
    assert_eq!(absent["skipped_scripts"][0]["script"], "init.m1scr");
    assert_eq!(absent["buses"][0]["frames_per_second"], 412.5);

    fs::rename(root.join("Init.m1scr"), scripts.join("INIT.M1SCR")).unwrap();
    project_error(root, &["multiple project functions", "INIT.M1SCR"]);
}
