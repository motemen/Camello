//! What the command line does, asked of the command line.
//!
//! These run the binary: what is under test is what a script sees — the exit
//! status, and what lands on standard output and in the files — and that is
//! the binary's to say, after `main` has turned an `Exit` into a number.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Source no parser can make sense of, so that every run of it reports.
const UNPARSABLE: &str = "my $foo = ;\nsub {\n";

fn camello(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_camello"))
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("failed to run camello")
}

fn camello_with_stdin(directory: &Path, arguments: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_camello"))
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run camello");
    child
        .stdin
        .as_mut()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("failed to write to camello");
    child.wait_with_output().expect("failed to run camello")
}

/// A source the parser reports on is left alone however it was handed over.
///
/// One path is the way an editor formatting on save and a pre-commit hook both
/// ask, so it is the path a best-effort rewrite of an unparsed file takes in
/// practice — and it was the one path that took it.
#[test]
fn one_unparsable_file_is_left_alone() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join("bad.pl");
    std::fs::write(&path, UNPARSABLE).expect("failed to write the fixture");

    let output = camello(directory.path(), &["format", "bad.pl"]);

    assert!(!output.status.success(), "an unparsed file exits non-zero");
    assert_eq!(
        std::fs::read_to_string(&path).expect("failed to read the fixture back"),
        UNPARSABLE,
        "the file was rewritten"
    );
}

/// A run over several paths already left it alone, and still does.
#[test]
fn an_unparsable_file_beside_a_good_one_is_left_alone() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("bad.pl"), UNPARSABLE).expect("failed to write");
    std::fs::write(directory.path().join("good.pl"), "my $foo=1;\n").expect("failed to write");

    let output = camello(directory.path(), &["format", "bad.pl", "good.pl"]);

    assert!(!output.status.success());
    assert_eq!(
        std::fs::read_to_string(directory.path().join("bad.pl")).expect("failed to read"),
        UNPARSABLE
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("good.pl")).expect("failed to read"),
        "my $foo = 1;\n",
        "the file beside it is still formatted"
    );
}

/// Standard input has no file to be left alone in, so what comes out is what
/// went in — "left alone" says the same thing wherever the result was going.
#[test]
fn unparsable_standard_input_comes_back_unchanged() {
    let directory = tempfile::tempdir().expect("a temporary directory");

    let output = camello_with_stdin(directory.path(), &["format"], UNPARSABLE);

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("output is utf-8"),
        UNPARSABLE
    );
}

/// `--stop-on-first-error` is still accepted, says it does nothing, and does
/// nothing: the input still comes back.
#[test]
fn stop_on_first_error_is_deprecated_and_changes_nothing() {
    let directory = tempfile::tempdir().expect("a temporary directory");

    let output = camello_with_stdin(
        directory.path(),
        &["format", "--stop-on-first-error"],
        UNPARSABLE,
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).expect("output is utf-8"),
        UNPARSABLE
    );
    assert!(String::from_utf8(output.stderr)
        .expect("output is utf-8")
        .contains("--stop-on-first-error is deprecated"));
}

/// The same for a file sent to standard output by name.
#[test]
fn an_unparsable_file_sent_to_stdout_comes_back_unchanged() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("bad.pl"), UNPARSABLE).expect("failed to write");

    let output = camello(directory.path(), &["format", "bad.pl", "-o", "-"]);

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("output is utf-8"),
        UNPARSABLE
    );
}

/// `--check` asks a question and writes nothing, so an unparsed file answers
/// with its diagnostics and the exit status, and nothing on standard output for
/// a pipeline to read as a name.
#[test]
fn check_on_an_unparsable_file_names_nothing_and_fails() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("bad.pl"), UNPARSABLE).expect("failed to write");

    let output = camello(directory.path(), &["format", "--check", "bad.pl"]);

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("output is utf-8"),
        "",
        "an unparsed file is not a file that would be reformatted"
    );
}

/// `check` says where a parse error is, in the text form and the JSON one,
/// since the line it names is often far from where the reader would look.
#[test]
fn check_names_the_line_and_column_of_a_parse_error() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(
        directory.path().join("bad.pl"),
        "use strict;\nmy $x = 1;\nsay $x +;\n",
    )
    .expect("failed to write");

    let text = camello(directory.path(), &["check", "bad.pl"]);
    assert_eq!(
        text.status.code(),
        Some(1),
        "a file that was not checked is not a clean one"
    );
    assert_eq!(
        String::from_utf8(text.stdout).expect("output is utf-8"),
        "bad.pl:3:9: parse error: expected an operand\n"
    );

    let json = camello(directory.path(), &["check", "--format", "json", "bad.pl"]);
    let entries: serde_json::Value = serde_json::from_slice(&json.stdout).expect("output is JSON");
    let entry = &entries[0];
    assert_eq!(entry["code"], "parse-error");
    assert_eq!(
        [
            &entry["line"],
            &entry["column"],
            &entry["end_line"],
            &entry["end_column"]
        ],
        [3, 9, 3, 10]
    );
}

/// A file that parses is formatted over itself, which is the point of all this.
#[test]
fn one_good_file_is_still_formatted() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join("good.pl");
    std::fs::write(&path, "my $foo=1;\n").expect("failed to write");

    let output = camello(directory.path(), &["format", "good.pl"]);

    assert!(output.status.success());
    assert_eq!(
        std::fs::read_to_string(&path).expect("failed to read"),
        "my $foo = 1;\n"
    );
}

/// Source the formatter changes, so that whether a file was touched shows.
const UNFORMATTED: &str = "my$x=1;\n";

/// A tree of `UNFORMATTED` files, at the paths given, under a fresh directory.
fn tree(files: &[&str]) -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("a temporary directory");
    for file in files {
        let path = directory.path().join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a parent"))
            .expect("failed to make the fixture's directory");
        std::fs::write(&path, UNFORMATTED).expect("failed to write the fixture");
    }
    directory
}

fn write(directory: &Path, file: &str, text: &str) {
    std::fs::write(directory.join(file), text).expect("failed to write the fixture");
}

fn touched(directory: &Path, file: &str) -> bool {
    std::fs::read_to_string(directory.join(file)).expect("failed to read the fixture back")
        != UNFORMATTED
}

/// `.gitignore` says what a walk does not descend into, and nothing about a
/// file somebody named.
#[test]
fn gitignore_applies_beneath_a_named_path_and_not_to_it() {
    let directory = tree(&["lib/Kept.pm", "lib/Built.pm"]);
    write(directory.path(), ".gitignore", "Built.pm\n");

    let output = camello(directory.path(), &["format", "lib"]);
    assert!(output.status.success(), "{output:?}");
    assert!(touched(directory.path(), "lib/Kept.pm"));
    assert!(
        !touched(directory.path(), "lib/Built.pm"),
        "a gitignored file was walked into"
    );

    let output = camello(directory.path(), &["format", "lib/Built.pm"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        touched(directory.path(), "lib/Built.pm"),
        "a named file was not formatted"
    );
}

/// `.camelloignore` says what camello is not to touch, and naming the file is
/// no exception — but the run says so, and it is not a failure.
#[test]
fn camelloignore_applies_to_a_named_file_too_and_says_so() {
    let directory = tree(&["lib/Kept.pm", "lib/Gen/Table.pm"]);
    write(directory.path(), ".camelloignore", "lib/Gen/\n");

    let output = camello(directory.path(), &["format", "lib"]);
    assert!(output.status.success(), "{output:?}");
    assert!(touched(directory.path(), "lib/Kept.pm"));
    assert!(!touched(directory.path(), "lib/Gen/Table.pm"));

    for named in ["lib/Gen/Table.pm", "lib/Gen"] {
        let output = camello(directory.path(), &["format", named]);
        assert!(output.status.success(), "{output:?}");
        assert!(
            !touched(directory.path(), "lib/Gen/Table.pm"),
            "{named} was formatted"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("ignored by `lib/Gen/`"),
            "{named}: the run did not say why: {stderr}"
        );
    }

    // To standard output, what comes out is what went in.
    let output = camello(directory.path(), &["format", "lib/Gen/Table.pm", "-o", "-"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), UNFORMATTED);
}

/// The nearest `.camelloignore` decides, the way a nested `.gitignore` does.
#[test]
fn a_nested_camelloignore_overrides_the_one_above_it() {
    let directory = tree(&["lib/Gen/Table.pm", "lib/Gen/Kept.pm"]);
    write(directory.path(), ".camelloignore", "lib/Gen/*.pm\n");
    write(directory.path(), "lib/Gen/.camelloignore", "!Kept.pm\n");

    let output = camello(directory.path(), &["format", "."]);
    assert!(output.status.success(), "{output:?}");
    assert!(!touched(directory.path(), "lib/Gen/Table.pm"));
    assert!(touched(directory.path(), "lib/Gen/Kept.pm"));

    let directory = tree(&["lib/Gen/Kept.pm"]);
    write(directory.path(), ".camelloignore", "lib/Gen/*.pm\n");
    write(directory.path(), "lib/Gen/.camelloignore", "!Kept.pm\n");
    let output = camello(directory.path(), &["format", "lib/Gen/Kept.pm"]);
    assert!(output.status.success(), "{output:?}");
    assert!(touched(directory.path(), "lib/Gen/Kept.pm"));
}

/// `--exclude` is this run's `.camelloignore`, relative to where it runs.
#[test]
fn exclude_leaves_out_what_it_matches_walked_or_named() {
    let directory = tree(&["lib/Kept.pm", "lib/Table.gen.pm"]);

    let output = camello(
        directory.path(),
        &["format", "lib", "--exclude", "*.gen.pm"],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(touched(directory.path(), "lib/Kept.pm"));
    assert!(!touched(directory.path(), "lib/Table.gen.pm"));

    let output = camello(
        directory.path(),
        &["format", "lib/Table.gen.pm", "--exclude", "lib/*.gen.pm"],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(!touched(directory.path(), "lib/Table.gen.pm"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--exclude `lib/*.gen.pm`"));
}

/// `--no-ignore` sets the files aside; what was typed for this run stays.
#[test]
fn no_ignore_reads_no_ignore_file_but_keeps_exclude() {
    let directory = tree(&["lib/Built.pm", "lib/Gen.pm", "lib/Table.gen.pm"]);
    write(directory.path(), ".gitignore", "Built.pm\n");
    write(directory.path(), ".camelloignore", "Gen.pm\n");

    let output = camello(
        directory.path(),
        &["format", "lib", "--no-ignore", "--exclude", "*.gen.pm"],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(touched(directory.path(), "lib/Built.pm"));
    assert!(touched(directory.path(), "lib/Gen.pm"));
    assert!(!touched(directory.path(), "lib/Table.gen.pm"));
}

/// `check` walks the way `format` does.
#[test]
fn check_leaves_out_what_format_does() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir(directory.path().join("lib")).expect("failed to make lib");
    write(directory.path(), "lib/Gen.pm", "my $unused = 1;\n");
    write(directory.path(), ".camelloignore", "Gen.pm\n");

    let output = camello(
        directory.path(),
        &["check", "lib", "--min-severity", "info"],
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Gen.pm"),
        "{output:?}"
    );

    let output = camello(
        directory.path(),
        &["check", "lib", "--min-severity", "info", "--no-ignore"],
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Gen.pm"),
        "{output:?}"
    );
}

/// A `.camelloignore` line that does not parse is an error, not a rule dropped.
#[test]
fn a_camelloignore_that_does_not_parse_is_an_error() {
    let directory = tree(&["lib/Gen.pm"]);
    write(directory.path(), "lib/.camelloignore", "Gen{.pm\n");

    let output = camello(directory.path(), &["format", "."]);
    assert!(!output.status.success(), "{output:?}");
    assert!(!touched(directory.path(), "lib/Gen.pm"));

    let output = camello(directory.path(), &["format", "lib/Gen.pm"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(!touched(directory.path(), "lib/Gen.pm"));
}

/// A flag says what this run is and `camello.toml` what the project is, so a
/// typed `--error-on` wins over the file even where it spells the default.
#[test]
fn a_typed_error_on_wins_over_the_config() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(
        directory.path().join("arity.pl"),
        "sub g { my ($a) = @_; return $a }\ng(1, 2);\n",
    )
    .expect("failed to write");
    std::fs::write(
        directory.path().join("camello.toml"),
        "[check]\nerror-on = \"warning\"\ntypes = true\n",
    )
    .expect("failed to write");

    let from_the_file = camello(directory.path(), &["check", "arity.pl"]);
    assert!(
        !from_the_file.status.success(),
        "the file's `error-on` fails the run on a warning"
    );

    let typed = camello(
        directory.path(),
        &["check", "--error-on", "error", "arity.pl"],
    );
    assert!(
        typed.status.success(),
        "`--error-on error` typed over the file is what this run asked for"
    );
}

/// Without `--types` a run reports nothing that rests on types: the arity
/// error below is there to be left out (`docs/types.md`, DIAG-0).
#[test]
fn types_are_reported_only_when_asked_for() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    write(
        directory.path(),
        "arity.pl",
        "use strict;\nuse warnings;\nsub g { my ($a) = @_; return $a }\ng(1, 2);\n",
    );
    let plain = camello(directory.path(), &["check", "arity.pl"]);
    let stdout = String::from_utf8(plain.stdout).expect("output is utf-8");
    assert!(plain.status.success(), "{stdout}");
    assert!(!stdout.contains("[arity]"), "{stdout}");

    let typed = camello(directory.path(), &["check", "--types", "arity.pl"]);
    let stdout = String::from_utf8(typed.stdout).expect("output is utf-8");
    assert!(stdout.contains("[arity]"), "{stdout}");
}

/// Without `--types` the cross-file returns are not inferred, and a value
/// only they could have named as an object held for its destructor is taken
/// to be one (`docs/types.md`, DIAG-0, DIAG-12d) — with `--types` the walk
/// names it, and the answer is the same. The walk reads the roots only, so
/// the modules are among them.
#[test]
fn a_guard_from_another_file_is_not_unused_either_way() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir_all(directory.path().join("lib")).expect("mkdir");
    write(
        directory.path(),
        "lib/Lock.pm",
        "package Lock;\nuse strict;\nuse warnings;\n\
         sub new { my $class = shift; return bless {}, $class }\n\
         sub DESTROY { 1 }\n1;\n",
    );
    write(
        directory.path(),
        "lib/Locker.pm",
        "package Locker;\nuse strict;\nuse warnings;\nuse Lock;\n\
         sub new { my $class = shift; return bless {}, $class }\n\
         sub lock { my $self = shift; return Lock->new }\n1;\n",
    );
    write(
        directory.path(),
        "run.pl",
        "use strict;\nuse warnings;\nuse Locker;\n\
         sub run { my $locker = Locker->new; my $held = $locker->lock; return 1 }\nrun();\n",
    );
    for arguments in [
        &["check", "--min-severity", "info", "run.pl", "lib"][..],
        &[
            "check",
            "--types",
            "--min-severity",
            "info",
            "run.pl",
            "lib",
        ][..],
    ] {
        let output = camello(directory.path(), arguments);
        let stdout = String::from_utf8(output.stdout).expect("output is utf-8");
        assert!(
            !stdout.contains("unused-variable"),
            "{arguments:?}: {stdout}"
        );
    }
}

/// A project module with a lowercase name is found the way any module is —
/// through `--inc` and `[check] lib` — and its `import` read, when the run
/// was pointed at the file that uses it and not at the module (`docs/lint.md`,
/// LINT-5e, LINT-5f). That is the language server's case too: one file open,
/// the module only a dependency. Each file is its own run, so that one `use t`
/// does not resolve `t` for the others.
#[test]
fn a_lowercase_module_is_read_without_being_checked() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir_all(directory.path().join("lib/t")).expect("mkdir");
    std::fs::create_dir_all(directory.path().join("lib/My")).expect("mkdir");
    let pragma = |package: &str| {
        format!(
            "package {package};\nuse strict;\nuse warnings;\n\n\
             sub import {{\n    strict->import;\n    warnings->import;\n}}\n\n1;\n"
        )
    };
    write(directory.path(), "lib/t.pm", &pragma("t"));
    write(directory.path(), "lib/t/helper.pm", &pragma("t::helper"));
    write(
        directory.path(),
        "lib/My/Test.pm",
        "package My::Test;\nuse strict;\nuse warnings;\n\n\
         sub import {\n    require t;\n    t->import;\n}\n\n1;\n",
    );
    for (file, module) in [
        ("t.pl", "t"),
        ("helper.pl", "t::helper"),
        ("test.pl", "My::Test"),
    ] {
        write(
            directory.path(),
            file,
            &format!("use {module};\nprint $nope;\n"),
        );
    }
    write(
        directory.path(),
        "camello.toml",
        "[check]\nlib = [\"lib\"]\n",
    );

    // `undeclared-variable` is what tells a module read from one taken on
    // trust: it is reported where `strict` is known to be on, and a module
    // the run cannot see is not known to turn it on.
    for file in ["t.pl", "helper.pl", "test.pl"] {
        let runs: [(&[&str], bool); 3] = [
            // Found through `--inc`, and through `[check] lib`.
            (
                &["check", "--no-cache", "--no-config", "--inc", "lib", file],
                true,
            ),
            (&["check", "--no-cache", file], true),
            // Found nowhere: no config and perl's own `@INC`. A module the
            // run cannot see turns both on for the lint rules, lowercase or
            // not, and nothing for `undeclared-variable`.
            (&["check", "--no-cache", "--no-config", file], false),
        ];
        for (arguments, found) in runs {
            let output = camello(directory.path(), arguments);
            let stdout = String::from_utf8(output.stdout).expect("output is utf-8");
            assert!(
                !stdout.contains("[missing-strict]") && !stdout.contains("[missing-warnings]"),
                "{arguments:?}:\n{stdout}"
            );
            assert_eq!(
                stdout.contains("[undeclared-variable]"),
                found,
                "{arguments:?}:\n{stdout}"
            );
        }
    }
}

/// perl's own pragmas are in its `@INC`, so they are found and read, and
/// `use integer` turns nothing on however its `import` sets `$^H`
/// (LINT-5e). This one reads the `@INC` of the perl on `PATH`.
#[test]
fn a_core_pragma_is_read_and_turns_nothing_on() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    write(
        directory.path(),
        "integer.pl",
        "use integer;\nprint 1 + 1;\n",
    );
    let output = camello(
        directory.path(),
        &["check", "--no-cache", "--no-config", "integer.pl"],
    );
    let stdout = String::from_utf8(output.stdout).expect("output is utf-8");
    assert!(
        stdout.contains("[missing-strict]") && stdout.contains("[missing-warnings]"),
        "{stdout}"
    );
}

/// `[check] lib` is what the project is, so it is a root for `use Foo` to
/// resolve in however the run was pointed — the way `camello lsp` already
/// reads it.
#[test]
fn lib_in_the_config_is_a_root_for_a_run_pointed_elsewhere() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir_all(directory.path().join("lib")).expect("mkdir");
    std::fs::create_dir_all(directory.path().join("t")).expect("mkdir");
    std::fs::write(
        directory.path().join("lib/Foo.pm"),
        "package Foo;\nsub new { my ($class) = @_; return bless {}, $class }\n1;\n",
    )
    .expect("failed to write");
    std::fs::write(
        directory.path().join("t/a.t"),
        "use Foo;\nmy $f = Foo->new;\n$f->nope;\n",
    )
    .expect("failed to write");
    std::fs::write(
        directory.path().join("camello.toml"),
        "[check]\nlib = [\"lib\"]\n",
    )
    .expect("failed to write");

    let output = camello(directory.path(), &["check", "--types", "t"]);
    let stdout = String::from_utf8(output.stdout).expect("output is utf-8");
    assert!(
        stdout.contains("[unknown-method]"),
        "`Foo` is resolved in `lib`, so `nope` is reported:\n{stdout}"
    );
}

/// Under `--check`, standard output is the list of paths and nothing else;
/// what is said about the run goes to standard error.
#[test]
fn format_check_keeps_standard_output_to_the_paths() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(directory.path().join("a.pl"), "my $x=1;\n").expect("failed to write");
    std::fs::write(directory.path().join("b.pl"), UNPARSABLE).expect("failed to write");

    let output = camello(directory.path(), &["format", "--check", "."]);
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("output is utf-8");
    let stderr = String::from_utf8(output.stderr).expect("output is utf-8");
    assert_eq!(stdout, "./a.pl\n", "one path per line, and only paths");
    assert!(stderr.contains("b.pl: left alone"), "{stderr}");
    assert!(stderr.contains("would be reformatted"), "{stderr}");
}

/// The exit statuses a script reads, each pinned to the number it is.
///
/// 1 is what a run was asked to fail on, and what a run that could not do what
/// it was asked at all exits with too; 2 is a source that does not parse where
/// the command was told to stop on it, or under `dev dump`.
#[test]
fn exit_statuses_are_the_numbers_scripts_read() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    write(directory.path(), "bad.pl", UNPARSABLE);
    write(directory.path(), "loose.pl", "my$foo=1;\n");
    write(directory.path(), "tidy.pl", "my $foo = 1;\n");
    write(
        directory.path(),
        "arity.pl",
        "sub g { my ($a) = @_; return $a }\ng(1, 2);\n",
    );

    for (arguments, expected) in [
        (&["format", "--check", "tidy.pl"][..], 0),
        (&["format", "--check", "loose.pl"], 1),
        (&["format", "--check", "tidy.pl", "loose.pl"], 1),
        (&["format", "--check", "bad.pl"], 1),
        (&["format", "--stop-on-first-error", "bad.pl"], 1),
        (&["format", "--encoding", "no-such-encoding", "tidy.pl"], 2),
        (
            &["check", "--types", "--error-on", "warning", "arity.pl"],
            1,
        ),
        (&["check", "--types", "--error-on", "error", "arity.pl"], 0),
        (&["check", "--error-on", "bogus", "arity.pl"], 2),
        (&["check", "--disable", "no-such-code", "arity.pl"], 2),
        (&["dev", "check", "tidy.pl"], 0),
        (
            &["dev", "check", "--only", "no-such-invariant", "tidy.pl"],
            2,
        ),
        (&["dev", "dump", "--quiet", "tidy.pl"], 0),
        (&["dev", "dump", "--quiet", "bad.pl"], 2),
    ] {
        let output = camello(directory.path(), arguments);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{arguments:?}: {output:?}"
        );
    }
}

/// `-e` formats the source it is given and writes it to standard output.
#[test]
fn eval_is_formatted_to_standard_output() {
    let directory = tempfile::tempdir().expect("a temporary directory");

    let output = camello(directory.path(), &["format", "-e", "my$var=1;"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "my $var = 1;\n");
}

/// `-E` reads `\n` in the source it is given as a newline before formatting it.
#[test]
fn eval_escape_turns_escapes_into_newlines() {
    let directory = tempfile::tempdir().expect("a temporary directory");

    let output = camello(
        directory.path(),
        &["format", "-E", "my$var=1;\\nprint $var;"],
    );

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "my $var = 1;\nprint $var;\n"
    );
}
