use std::{fs, process::Command};

#[test]
fn rejected_print_never_emits_a_partial_report() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("print.gcode");
    let prefix = "G90\nM83\nG1 X1 Y2 E1\nG1 Z1\nG1 X2 Y3 E1\n";
    for (tail, flags) in [
        ("G3 X1 Y2\n", &[][..]),            // Missing arc center.
        ("G54\n", &["--strict"][..]),       // Strict checks happen after parsing.
        ("", &["--layer", "1000"][..]),     // Selection checked after parsing.
        ("", &["--max-segments", "1"][..]), // The parser already saw a valid move.
    ] {
        fs::write(&input, format!("{prefix}{tail}")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_gcv"))
            .arg(&input)
            .arg("--stats")
            .args(flags)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}
