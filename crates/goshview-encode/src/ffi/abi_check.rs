//! Compares hand-written declarations with what a C compiler makes of the
//! real headers.

use std::path::PathBuf;
use std::process::Command;

/// Compiles a program that prints each C expression, and returns what it
/// printed. `None`, after saying why, when the compiler or header is
/// missing.
pub fn evaluate(
    name: &str,
    preamble: &str,
    include: Option<&str>,
    expressions: &[&str],
) -> Option<Vec<usize>> {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("goshview-abi-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("abi.c");
    let program = dir.join("abi");
    let mut text = format!(
        "#include <stddef.h>\n#include <stdint.h>\n#include <stdio.h>\n{preamble}\nint main(void) {{\n"
    );
    for expression in expressions {
        text += &format!("    printf(\"%zu\\n\", (size_t)({expression}));\n");
    }
    text += "    return 0;\n}\n";
    std::fs::write(&source, text).unwrap();

    let mut compiler = Command::new("cc");
    compiler.arg("-o").arg(&program).arg(&source);
    if let Some(include) = include {
        compiler.arg("-I").arg(include);
    }
    let output = match compiler.output() {
        Ok(output) if output.status.success() => Command::new(&program).output().unwrap(),
        Ok(output) => {
            let errors = String::from_utf8_lossy(&output.stderr).into_owned();
            // Only a missing header is a reason to skip; anything else
            // means the expressions no longer match the header.
            assert!(
                errors.contains("No such file or directory"),
                "could not compile the {name} check:\n{errors}"
            );
            eprintln!("skipping the {name} ABI check: its headers are not installed");
            std::fs::remove_dir_all(&dir).ok();
            return None;
        }
        Err(error) => {
            eprintln!("skipping the {name} ABI check: no C compiler ({error})");
            std::fs::remove_dir_all(&dir).ok();
            return None;
        }
    };
    std::fs::remove_dir_all(&dir).ok();
    Some(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect(),
    )
}

/// Fails with every expression whose value differs from the Rust one.
pub fn compare(name: &str, checks: &[(&str, usize)], actual: &[usize]) {
    let wrong: Vec<String> = checks
        .iter()
        .zip(actual)
        .filter(|((_, rust), c)| rust != *c)
        .map(|((expression, rust), c)| format!("{expression}: C {c}, Rust {rust}"))
        .collect();
    assert_eq!(checks.len(), actual.len());
    assert!(wrong.is_empty(), "{name} differs:\n{}", wrong.join("\n"));
}
