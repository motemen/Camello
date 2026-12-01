use super::*;
use crate::format_perl;
use std::fs;
use tempfile::tempdir;

/// The defaults, for the tests that are not about options.
fn layout() -> FormatterOptions {
    FormatterOptions::default()
}

#[test]
fn a_file_is_formatted_over_itself() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let file_path = dir.path().join("write_test.pl");
    fs::write(&file_path, "my$var=1;")?;

    let exit = format_file(
        Some(file_path.clone()),
        None,
        None,
        None,
        false,
        None,
        &Encodings::default(),
        &layout(),
    )?;
    assert_eq!(exit, Exit::Success);

    let written = fs::read_to_string(&file_path)?;
    let (expected, _) = format_perl("my$var=1;");
    assert_eq!(written, expected);

    Ok(())
}

/// `--output -` is the way to ask for the formatted text without the file
/// it came from being the place it lands.
#[test]
fn output_to_stdout_leaves_the_input_alone() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let file_path = dir.path().join("untouched.pl");
    fs::write(&file_path, "my$var=1;")?;

    let exit = format_file(
        Some(file_path.clone()),
        None,
        None,
        None,
        false,
        Some(PathBuf::from("-")),
        &Encodings::default(),
        &layout(),
    )?;
    assert_eq!(exit, Exit::Success);

    assert_eq!(fs::read_to_string(&file_path)?, "my$var=1;");
    Ok(())
}

#[test]
fn test_check_mode() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let file_path = dir.path().join("formatted.pl");
    fs::write(&file_path, "my $var = 1;\n")?; // Use actual newline, not escaped

    // Check that the file is correctly formatted
    let exit = format_file(
        Some(file_path),
        None,
        None,
        None,
        true,
        None,
        &Encodings::default(),
        &layout(),
    )?;
    assert_eq!(exit, Exit::Success);

    Ok(())
}

/// `--check` on one file that is not formatted fails, and leaves it as it
/// was.
#[test]
fn check_on_an_unformatted_file_fails() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("unformatted.pl");
    fs::write(&path, "my$var=1;\n")?;

    let exit = format_file(
        Some(path.clone()),
        None,
        None,
        None,
        true,
        None,
        &Encodings::default(),
        &layout(),
    )?;

    assert_eq!(exit, Exit::Failure);
    assert_eq!(fs::read_to_string(&path)?, "my$var=1;\n");
    Ok(())
}

/// A source that does not parse is a failure, and is left alone.
#[test]
fn one_unparsable_source_fails() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("bad.pl");
    fs::write(&path, "my $foo = ;\n")?;

    let exit = format_file(
        Some(path.clone()),
        None,
        None,
        None,
        false,
        None,
        &Encodings::default(),
        &layout(),
    )?;
    assert_eq!(exit, Exit::Failure);
    assert_eq!(fs::read_to_string(&path)?, "my $foo = ;\n");
    Ok(())
}

/// A file goes out in the encoding it came in: formatting is a question
/// about the layout, and answering it in other bytes than the ones asked
/// about is a second change nobody asked for.
#[test]
fn a_file_is_written_back_in_its_own_encoding() -> Result<(), Box<dyn std::error::Error>> {
    let text = "my $var = \"こんにちは\";";
    let (expected, _) = format_perl(text);

    for label in ["utf-8", "euc-jp", "shift_jis"] {
        let encoding =
            encoding_rs::Encoding::for_label(label.as_bytes()).expect("a known encoding");
        let dir = tempdir()?;
        let path = dir.path().join("greeting.pl");
        let (encoded, _, _) = encoding.encode(text);
        fs::write(&path, &*encoded)?;

        let exit = format_file(
            Some(path.clone()),
            None,
            None,
            None,
            false,
            None,
            &Encodings::parse(Some(label))?,
            &layout(),
        )?;
        assert_eq!(exit, Exit::Success);

        let written = fs::read(&path)?;
        let (decoded, _, had_errors) = encoding.decode(&written);
        assert!(!had_errors, "{label}: came back in some other encoding");
        assert_eq!(decoded, expected, "{label}");
    }

    Ok(())
}

/// Which encoding a file is in is a property of the file, not of the run:
/// half a tree converted to utf-8 is one `--encoding` away from being
/// formatted, and each half comes back the way it was.
#[test]
fn each_file_gets_the_first_candidate_that_reads_it() -> Result<(), Box<dyn std::error::Error>> {
    let text = "my $var=\"こんにちは\";\n";
    let (expected, _) = format_perl(text);
    let encodings = Encodings::parse(Some("utf-8,euc-jp"))?;

    let dir = tempdir()?;
    for (name, encoding) in [
        ("converted.pl", encoding_rs::UTF_8),
        ("legacy.pl", encoding_rs::EUC_JP),
    ] {
        let path = dir.path().join(name);
        let (encoded, _, _) = encoding.encode(text);
        fs::write(&path, &*encoded)?;

        let report = format_one(&path, false, &encodings, &layout());

        assert_eq!(report.failure, None, "{name}");
        assert!(report.changed, "{name}");
        let written = fs::read(&path)?;
        let (decoded, _, had_errors) = encoding.decode(&written);
        assert!(!had_errors, "{name}: came back in some other encoding");
        assert_eq!(decoded, expected, "{name}");
    }

    Ok(())
}

/// Bytes no candidate can read are a file left alone, named in the report.
#[test]
fn a_file_no_candidate_reads_is_left_alone() -> Result<(), Box<dyn std::error::Error>> {
    let encodings = Encodings::parse(Some("utf-8"))?;
    let dir = tempdir()?;
    let path = dir.path().join("legacy.pl");
    let (encoded, _, _) = encoding_rs::EUC_JP.encode("my $var = \"こんにちは\";\n");
    fs::write(&path, &*encoded)?;

    let report = format_one(&path, false, &encodings, &layout());

    assert_eq!(report.failure.as_deref(), Some("not decodable as UTF-8"));
    assert_eq!(fs::read(&path)?, *encoded);
    Ok(())
}

#[cfg(unix)]
#[test]
fn directory_walk_does_not_follow_symlinks() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let dir = tempdir()?;
    fs::write(dir.path().join("one.pl"), "1;\n")?;
    symlink(dir.path(), dir.path().join("cycle"))?;

    let mut files = Vec::new();
    collect_perl_files(
        dir.path(),
        &["pl"],
        &camello_sema::workspace::Ignore::default(),
        &mut files,
    )?;

    assert_eq!(files, [dir.path().join("one.pl")]);
    Ok(())
}

/// Every worker's result lands in its own slot, so the order out is the
/// order in however the threads were scheduled.
#[test]
fn parallel_results_keep_their_order() {
    let items: Vec<usize> = (0..1000).collect();
    for jobs in [None, Some(1), Some(4), Some(64)] {
        let doubled = in_parallel(&items, jobs, |item| item * 2);
        assert_eq!(
            doubled,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
    }
}

#[test]
fn a_directory_is_formatted_in_place() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    fs::create_dir(dir.path().join("nested"))?;
    fs::write(dir.path().join("a.pl"), "my $x=1;\n")?;
    fs::write(dir.path().join("nested/b.pm"), "my $y = 2;\n")?;
    // Not one of the extensions a walk picks up, but handed over by name
    // here, so it is formatted like the others; only `a.pl` and `b.pm` are
    // checked.
    fs::write(dir.path().join("notes.txt"), "my $z=3;\n")?;

    let reports = in_parallel(
        &[
            dir.path().join("a.pl"),
            dir.path().join("nested/b.pm"),
            dir.path().join("notes.txt"),
        ],
        None,
        |path| {
            format_one(
                path,
                false,
                &Encodings::parse(None).expect("a default"),
                &layout(),
            )
        },
    );
    assert!(reports.iter().all(|report| report.failure.is_none()));
    assert_eq!(fs::read_to_string(dir.path().join("a.pl"))?, "my $x = 1;\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("nested/b.pm"))?,
        "my $y = 2;\n"
    );

    Ok(())
}

/// A file the parser had something to say about is reported, not rewritten.
#[test]
fn a_file_with_diagnostics_is_left_alone() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("broken.pl");
    fs::write(&path, "my $z=;\n")?;

    let report = format_one(&path, false, &Encodings::parse(None)?, &layout());

    assert!(!report.diagnostics.is_empty());
    assert!(!report.changed);
    assert_eq!(fs::read_to_string(&path)?, "my $z=;\n");

    Ok(())
}

#[test]
fn a_directory_or_several_paths_is_a_tree() {
    let dir = tempdir().expect("a temporary directory");
    assert!(is_a_tree(&[dir.path().to_path_buf()]));
    assert!(is_a_tree(&[PathBuf::from("a.pl"), PathBuf::from("b.pl")]));
    assert!(!is_a_tree(&[PathBuf::from("a.pl")]));
    assert!(!is_a_tree(&[]));
}
