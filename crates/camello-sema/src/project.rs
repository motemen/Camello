//! A project, as the analysis needs it, and the one way an analysis of it is
//! built.
//!
//! Two front ends read the same `camello.toml` and run the same two passes
//! over it (`docs/typecheck.md`, "Data flow"), and the passes are a call-order
//! protocol: every file declared, the dependencies followed, the graph linked,
//! the returns inferred, and only then a body checked. That order is written
//! here once. What `camello check` and `camello lsp` add on top — standard
//! input and encodings, printing and the exit status; single-file mode, the
//! incremental loop and its fingerprints — is theirs.

use std::path::{Path, PathBuf};

use crate::annotate::Dialect;
use crate::decl::FileDecls;
use crate::{resolve, Analysis, Options};

/// Where a project's modules are, how its files are read, and what a run
/// over it reports.
#[derive(Debug, Clone, Default)]
pub struct Project {
    /// The directories `use Foo` resolves in first: what the run was pointed
    /// at, then `[check] lib`.
    pub roots: Vec<PathBuf>,
    /// Directories of stub modules, which shadow the real ones.
    pub stubs: Vec<PathBuf>,
    /// The include path, searched after the stubs. Empty unless the caller
    /// asked for one: whether to ask the perl on `PATH` for its `@INC`
    /// ([`resolve::perl_inc`]) is a question each front end answers itself.
    pub inc: Vec<PathBuf>,
    /// Where the declaration cache lives, or `None` for no cache.
    pub cache_dir: Option<PathBuf>,
    /// What this project's own modules stand in for (`camello.toml`,
    /// `read-as`). Every file a build reads, its dependencies included, is
    /// read under it.
    pub dialect: Dialect,
    /// What a check over this project reports.
    pub options: Options,
}

/// How [`Project::build`] goes about it.
#[derive(Debug, Clone, Copy)]
pub struct Build {
    /// How many files to read at once; `None` is one per core.
    pub jobs: Option<usize>,
    /// Read the given files' declarations through the cache, as every
    /// dependency's are, rather than parsing each afresh.
    pub cache_roots: bool,
    /// Follow every `use` out of the given files, transitively, and fold
    /// what each resolves to into the graph as declarations.
    pub dependencies: bool,
    pub returns: ReturnInference,
}

impl Build {
    /// A graph of one file and nothing else: what a buffer is analysed in
    /// before the workspace index is ready, or outside any workspace, and what
    /// [`crate::check_file`] asks about. No module is looked for, and the
    /// returns are what the declaration pass read off the file itself.
    pub const ALONE: Build = Build {
        jobs: Some(1),
        cache_roots: false,
        dependencies: false,
        returns: ReturnInference::FileLocal,
    };
}

/// What a build does about the returns no single file could see
/// (`docs/return-inference.md`, "Tier 2").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnInference {
    /// Walk them over the whole graph, in rounds over the given files
    /// ([`Analysis::infer_returns`]).
    Program,
    /// Leave them unwalked, and say so to the body pass: a run that reports nothing
    /// resting on a type need not pay for the walk.
    Skipped,
    /// Leave them as the declaration pass found them, and say nothing: a
    /// graph of one file, where the cross-file half is absent rather than
    /// skipped.
    FileLocal,
}

/// A built analysis, and the files it could not read.
pub struct Built {
    pub analysis: Analysis,
    /// The given files `read` had no text for. They are not in the graph.
    pub unread: Vec<PathBuf>,
}

impl Project {
    /// An analysis of this project over no files yet: resolving modules under
    /// the roots, the stubs and the include path, through the cache, in the
    /// project's dialect.
    #[must_use]
    pub fn analysis(&self) -> Analysis {
        let mut analysis = Analysis {
            resolver: resolve::Resolver::new(
                self.roots.clone(),
                self.stubs.clone(),
                self.inc.clone(),
            ),
            cache: self.cache(),
            ..Analysis::default()
        };
        analysis.program.set_dialect(self.dialect.clone());
        analysis
    }

    /// The declaration cache under [`Project::cache_dir`], or one that
    /// stores nothing.
    #[must_use]
    pub fn cache(&self) -> resolve::Cache {
        resolve::Cache::new(self.cache_dir.clone())
    }

    /// One file's declarations under this project's dialect, through its
    /// cache ([`crate::read_declarations`]).
    #[must_use]
    pub fn declarations(&self, path: &Path, source: &str) -> FileDecls {
        crate::read_declarations(path, source, &self.dialect, &self.cache())
    }

    /// Build the analysis of `files`: every one of them declared, the
    /// dependencies followed, the graph linked and the returns inferred, as
    /// `how` says.
    ///
    /// Two phases (`docs/typecheck.md`, "Data flow"): every file's
    /// declarations first, so that a call in the first file can see a sub
    /// declared in the last, and the bodies afterwards — which is the
    /// caller's, file by file, through [`Analysis::check`]. A file is parsed
    /// once in each phase rather than held between them — a rowan tree is not
    /// `Send`, and a corpus the size of @INC would be a lot of trees to keep.
    ///
    /// `read` rather than the text: the declaration pass reads each file on a
    /// worker of its own, and the return walk reads again only the files it
    /// has something left to resolve in.
    pub fn build(
        &self,
        files: &[PathBuf],
        read: impl Fn(&Path) -> Option<String> + Sync,
        how: Build,
    ) -> Built {
        self.build_noting(files, read, how, |_, _| {})
    }

    /// [`Project::build`], showing `noted` each given file's declarations as
    /// they go into the graph — before [`Analysis::link`] rewrites them, which
    /// is what the language server's declaration fingerprints are taken
    /// from (`docs/lsp.md`, "Incremental reanalysis").
    pub fn build_noting(
        &self,
        files: &[PathBuf],
        read: impl Fn(&Path) -> Option<String> + Sync,
        how: Build,
        noted: impl FnMut(&Path, &FileDecls),
    ) -> Built {
        self.build_beside(files, &[], read, how, noted)
    }

    /// The build itself, with `beside` declared after `files` as a
    /// dependency is: never reported on and never walked for its returns,
    /// but in the graph whether or not anything `use`s it. What the fixture
    /// harness reads a fixture's stubs as.
    pub(crate) fn build_beside(
        &self,
        files: &[PathBuf],
        beside: &[PathBuf],
        read: impl Fn(&Path) -> Option<String> + Sync,
        how: Build,
        mut noted: impl FnMut(&Path, &FileDecls),
    ) -> Built {
        let mut analysis = self.analysis();
        let all: Vec<&PathBuf> = files.iter().chain(beside).collect();
        let declared = crate::workspace::in_parallel(&all, how.jobs, |path| {
            let source = read(path)?;
            Some(if how.cache_roots {
                crate::read_declarations(path, &source, &self.dialect, &analysis.cache)
            } else {
                let parsed = camello_syntax::parse::parse(&source);
                crate::decl::declare_in(&parsed.syntax(), &self.dialect)
            })
        });
        let mut unread = Vec::new();
        for (at, (path, decls)) in all.into_iter().zip(declared).enumerate() {
            let in_roots = at < files.len();
            match decls {
                Some(decls) => {
                    if in_roots {
                        noted(path, &decls);
                    }
                    analysis.add(path, decls, in_roots);
                }
                None => unread.push(path.clone()),
            }
        }
        // Everything a given file `use`s, transitively, as declarations — an
        // ancestor two modules away is what decides whether "no such method"
        // may be said at all.
        if how.dependencies {
            analysis.resolve_dependencies();
        }
        // The declaration phase is closed: a type library read anywhere in
        // the build now stands behind every annotation that named it.
        analysis.link();
        // And the returns a single file could not see are filled in over the
        // whole graph. Between `link` and the per-file pass, because what it
        // installs is what that pass reads at every call site. Its rounds
        // parse the bodies again — the honest cost of the feature, and the
        // reason the files given are what it walks rather than everything the
        // resolver dragged in: a dependency contributes whatever tier 1 read
        // off it inside the declaration pass and no more.
        match how.returns {
            ReturnInference::Program => analysis.infer_returns(files, how.jobs, &read),
            ReturnInference::Skipped => analysis.skip_return_inference(),
            ReturnInference::FileLocal => {}
        }
        Built { analysis, unread }
    }

    /// A graph of one file and nothing else ([`Build::ALONE`]), from text the
    /// caller already has.
    #[must_use]
    pub fn alone(&self, path: &Path, source: &str) -> Analysis {
        let files = [path.to_path_buf()];
        self.build(&files, |_| Some(source.to_string()), Build::ALONE)
            .analysis
    }
}
