//! The `dev` commands that print what camello sees: `dev dump`'s tree and
//! `dev index`'s corpus bars.

use super::*;

/// `camello dev index`: the language server's corpus bars, printed.
///
/// The measurement is `camello-lsp`'s — it is that crate's index and that
/// crate's edit loop — and what is here is the printing, the way the corpus
/// script contributes a corpus and the binary contributes the questions.
pub(super) fn run_index_bar(
    paths: Vec<PathBuf>,
    edits: Option<usize>,
    edit_file: Option<PathBuf>,
    cache: bool,
) -> Result<()> {
    let roots = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths
    };
    let (mut index, bar) = camello_lsp::bar::index_bar(roots, cache);
    println!(
        "index: {} files, {} packages, {} subs in {:.2}s{}",
        bar.files,
        bar.packages,
        bar.subs,
        bar.elapsed.as_secs_f64(),
        match bar.peak_rss_kb {
            Some(kb) => format!(", peak rss {:.1} MiB", kb as f64 / 1024.0),
            None => String::new(),
        }
    );

    let Some(edits) = edits else { return Ok(()) };
    let target = match edit_file {
        Some(path) => Some(path),
        None => index
            .analysis
            .program()
            .files()
            .next()
            .map(|entry| entry.path.clone()),
    };
    let Some(target) = target else {
        return Err(miette::miette!("nothing was indexed, so nothing to retype"));
    };
    let Some(loop_bar) = camello_lsp::bar::edit_bar(&mut index, &target, edits) else {
        return Err(miette::miette!("could not read {}", target.display()));
    };
    println!(
        "edit loop: {} edits to {} in {:.2}s ({:.1} ms each), {}",
        loop_bar.edits,
        target.display(),
        loop_bar.elapsed.as_secs_f64(),
        loop_bar.elapsed.as_secs_f64() * 1000.0 / loop_bar.edits.max(1) as f64,
        plural(loop_bar.declaration_changes, "declaration change"),
    );
    Ok(())
}

pub(super) fn dump_file(
    path: Option<&Path>,
    eval: Option<String>,
    eval_escape: Option<String>,
    quiet: bool,
    very_quiet: bool,
    stop_on_first_error: bool,
    encodings: &Encodings,
) -> Result<Exit> {
    // Read from file or standard input
    let (input, source_name, _) = read_source(path, eval, eval_escape, encodings)?;
    let (syntax, errors) = parse_perl(&input);

    if !errors.is_empty() {
        if !very_quiet {
            eprintln!("Parse errors in '{source_name}':");
            let shown = if stop_on_first_error { 1 } else { errors.len() };
            for error in errors.into_iter().take(shown) {
                eprintln!("{:?}", Report::new(error));
            }
            // Still dump the parsed AST for debugging, but exit with code 2.
            if !quiet {
                println!("Parsed AST for '{source_name}':");
                print!("{}", dump_tree(&syntax));
            }
        }
        Ok(Exit::ParseError)
    } else {
        if !quiet && !very_quiet {
            println!("Parsed AST for '{source_name}':");
            print!("{}", dump_tree(&syntax));
        }
        Ok(Exit::Success)
    }
}

/// The tree as `dev dump` prints it: rowan's own shape, plus the name of the
/// `ast` view that casts from each node.
///
/// The second column is the point (`docs/typecheck.md`, milestone 1). A reader
/// looking at a dump is usually about to write a recogniser, and the question
/// they have is "what do I cast this to" — which the kind alone does not
/// answer, since `SUBSCRIPT` and `HASH_SUBSCRIPT_EXPR` are different nodes and
/// `has` is a `LIST_CALL_EXPR` like every other bareword.
pub(super) fn dump_tree(root: &camello_syntax::SyntaxNode) -> String {
    use camello_syntax::lang::NodeExt;

    fn walk(node: &camello_syntax::SyntaxNode, depth: usize, out: &mut String) {
        let kind = node.node_kind();
        let range = node.text_range();
        out.push_str(&"  ".repeat(depth));
        out.push_str(&format!(
            "{}@{}..{}  {}\n",
            kind.name(),
            usize::from(range.start()),
            usize::from(range.end()),
            kind.view_name()
        ));
        for child in node.children_with_tokens() {
            match child {
                rowan::NodeOrToken::Node(node) => walk(&node, depth + 1, out),
                rowan::NodeOrToken::Token(token) => {
                    let range = token.text_range();
                    out.push_str(&"  ".repeat(depth + 1));
                    out.push_str(&format!(
                        "{:?}@{}..{} {:?}\n",
                        token.kind(),
                        usize::from(range.start()),
                        usize::from(range.end()),
                        token.text()
                    ));
                }
            }
        }
    }

    let mut out = String::new();
    walk(root, 0, &mut out);
    out
}
