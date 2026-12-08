//! What the walk knows about each variable as it goes: the environment,
//! and the paths into a value that narrowing can say something about.

use super::*;

/// What each lexical holds, as far as the walk has got.
#[derive(Debug, Clone, Default)]
pub(super) struct Env {
    pub(super) vars: HashMap<(Sigil, String), Type>,
    /// What a condition said about an element reached by constant subscripts
    /// (`$self->{row}`, `$a->[0]`), which is all an element is ever narrowed
    /// by: nothing assigns a type to one (`docs/types.md`, NARROW-9).
    pub(super) paths: HashMap<Path, Type>,
    /// Variables bound together from one `Either` shape, so that what a
    /// condition says of one picks the alternatives the others come from
    /// (`docs/types.md`, NARROW-10).
    pub(super) ties: Vec<Tie>,
}

/// `my ($t, $err) = f()` where `f` returns `(Thing, Undef) | (Undef, Err)`:
/// the variables, by position, and the alternatives still possible.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Tie {
    pub(super) vars: Vec<(Sigil, String)>,
    pub(super) alternatives: Vec<Vec<Type>>,
}

/// A variable and the constant subscripts written after it: `$h->{a}[0]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Path {
    pub(super) root: (Sigil, String),
    pub(super) steps: Vec<PathStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum PathStep {
    Key(String),
    Index(i64),
}

impl Path {
    pub(super) fn starts_with(&self, prefix: &Path) -> bool {
        self.root == prefix.root && self.steps.starts_with(&prefix.steps)
    }

    /// The path through each step of a chain, for as long as there is one:
    /// `None` from the first step that is not a constant `->{k}` or `->[0]`.
    /// The diagnostic's subject and the narrowed path come from the same
    /// decomposition, so the two cannot disagree about what was written.
    pub(super) fn of_chain(chain: &ast::SubscriptChain) -> Vec<Option<Path>> {
        let steps = chain.steps();
        let mut path = Variable::cast(chain.base().clone())
            .filter(|variable| variable.sigil() == Sigil::Scalar && arrowed(steps.first()))
            .and_then(|variable| Some((variable.sigil(), variable.name()?)))
            .map(|root| Path {
                root,
                steps: Vec::new(),
            });
        steps
            .iter()
            .map(|step| {
                let next = match step {
                    ast::Step::Hash { key: Some(key), .. } => Some(PathStep::Key(key.clone())),
                    ast::Step::Array {
                        index: Some(index), ..
                    } => Some(PathStep::Index(*index)),
                    _ => None,
                };
                path = match (path.take(), next) {
                    (Some(mut path), Some(next)) => {
                        path.steps.push(next);
                        Some(path)
                    }
                    _ => None,
                };
                path.clone()
            })
            .collect()
    }

    /// The path a subscript expression names, if it is one.
    pub(super) fn of(node: &SyntaxNode) -> Option<Path> {
        let chain = ast::SubscriptChain::cast(node.clone())?;
        Path::of_chain(&chain).pop().flatten()
    }

    /// Where an assignment through a chain may have written: the constant
    /// part of it, since `$h->{$k} = ...` may be any key under `$h`.
    pub(super) fn written_by(chain: &ast::SubscriptChain) -> Option<Path> {
        let root = Variable::cast(chain.base().clone())
            .and_then(|variable| Some((variable.sigil(), variable.name()?)))?;
        // An index is coarsened to the array it indexes: `$a->[0]` and
        // `$a->[-1]` are one element when the array holds one, so a write to
        // either may change what is known of the other.
        let constant = Path::of_chain(chain)
            .into_iter()
            .map_while(|path| path)
            .last()
            .map(|mut path| {
                if matches!(path.steps.last(), Some(PathStep::Index(_))) {
                    path.steps.pop();
                }
                path
            });
        Some(constant.unwrap_or(Path {
            root,
            steps: Vec::new(),
        }))
    }
}

impl Env {
    pub(super) fn get(&self, sigil: Sigil, name: &str) -> Type {
        self.vars
            .get(&(sigil, name.to_string()))
            .cloned()
            .unwrap_or(Type::Unknown)
    }

    pub(super) fn set(&mut self, sigil: Sigil, name: &str, ty: Type) {
        self.vars.insert((sigil, name.to_string()), ty);
    }

    /// A new value for a variable, which takes with it whatever was known
    /// about the elements under it.
    pub(super) fn bind(&mut self, sigil: Sigil, name: &str, ty: Type) {
        self.forget(&Path {
            root: (sigil, name.to_string()),
            steps: Vec::new(),
        });
        let key = (sigil, name.to_string());
        self.ties.retain(|tie| !tie.vars.contains(&key));
        self.set(sigil, name, ty);
    }

    /// Keep only the alternatives of each tie holding `sigil name` whose slot
    /// for it `keep` allows, and read the other variables of the tie back off
    /// what is left.
    pub(super) fn refine(&mut self, sigil: Sigil, name: &str, keep: impl Fn(&Type) -> bool) {
        let key = (sigil, name.to_string());
        let mut updates = Vec::new();
        for tie in &mut self.ties {
            let Some(at) = tie.vars.iter().position(|var| *var == key) else {
                continue;
            };
            let left: Vec<Vec<Type>> = tie
                .alternatives
                .iter()
                .filter(|alternative| keep(&alternative[at]))
                .cloned()
                .collect();
            // Nothing left is a contradiction, which is a reading gone wrong
            // rather than code that cannot run: say nothing.
            if left.is_empty() || left.len() == tie.alternatives.len() {
                continue;
            }
            tie.alternatives = left;
            for (index, var) in tie.vars.iter().enumerate() {
                if index != at {
                    let slot = Type::union(
                        tie.alternatives
                            .iter()
                            .map(|alt| alt[index].clone())
                            .collect(),
                    );
                    updates.push((var.clone(), slot));
                }
            }
        }
        for ((sigil, name), slot) in updates {
            // What was already narrowed out of the variable stays out.
            let slot = if self.get(sigil, &name).is_maybe() {
                slot
            } else {
                slot.without_undef()
            };
            self.set(sigil, &name, slot);
        }
    }

    /// Drop what was known about `path` and every element under it.
    pub(super) fn forget(&mut self, path: &Path) {
        self.paths.retain(|known, _| !known.starts_with(path));
    }

    pub(super) fn narrow(&mut self, subject: &Subject, claim: &Claim) {
        match (subject, claim) {
            (Subject::Variable(sigil, name), Claim::Is(ty)) => {
                self.set(*sigil, name, ty.clone());
                if !ty.is_maybe() && !ty.is_unknown() {
                    self.refine(*sigil, name, |slot| *slot != Type::Undef);
                }
            }
            (Subject::Variable(sigil, name), Claim::Falsy) => {
                self.refine(*sigil, name, |slot| !always_true(slot));
            }
            (Subject::Variable(sigil, name), Claim::Undefined) => {
                self.refine(*sigil, name, |slot| slot.is_maybe() || slot.is_unknown());
            }
            (Subject::Path(path), Claim::Is(ty)) => {
                self.paths.insert(path.clone(), ty.clone());
            }
            (Subject::Path(_), _) => {}
        }
    }

    /// What the walk knows of `subject` here.
    pub(super) fn get_subject(&self, subject: &Subject, fallback: impl FnOnce() -> Type) -> Type {
        match subject {
            Subject::Variable(sigil, name) => self.get(*sigil, name),
            Subject::Path(path) => self.paths.get(path).cloned().unwrap_or_else(fallback),
        }
    }

    /// What both branches agree on, which is the union of what each says.
    ///
    /// A path one side never narrowed is that side's un-narrowed type, which
    /// is the one the walk recomputes without it, so only a path both sides
    /// narrowed survives.
    pub(super) fn join(&mut self, other: &Env) {
        for (key, ty) in &other.vars {
            let merged = match self.vars.get(key) {
                Some(mine) => Type::union(vec![mine.clone(), ty.clone()]),
                None => ty.clone(),
            };
            self.vars.insert(key.clone(), merged);
        }
        self.paths.retain(|path, mine| match other.paths.get(path) {
            Some(theirs) => {
                *mine = Type::union(vec![mine.clone(), theirs.clone()]);
                true
            }
            None => false,
        });
        // A tie both sides kept is still one, over what either left possible.
        self.ties.retain_mut(|tie| {
            let Some(theirs) = other.ties.iter().find(|theirs| theirs.vars == tie.vars) else {
                return false;
            };
            for alternative in &theirs.alternatives {
                if !tie.alternatives.contains(alternative) {
                    tie.alternatives.push(alternative.clone());
                }
            }
            true
        });
    }
}
