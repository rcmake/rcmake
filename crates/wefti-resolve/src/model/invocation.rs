//! Process invocations with a compact in-memory form.
//!
//! The compile steps of one target repeat the same compiler, flag, define, and include
//! words. [`CommandArgs`] stores such a run of words once, in an [`Arc`], and gives each
//! step only the words that differ. [`Invocation`] also drops the shell text when it
//! can render the same bytes again from the arguments, so each command exists once in memory.

use std::borrow::Cow;
use std::sync::Arc;

use wefti_base::{
    BString,
    shell::{quote, windows_argument},
};

use super::LinkResponse;

/// The words of a command: a shared prefix followed by words that belong to one command.
#[derive(Clone, Debug, Default, Eq)]
pub struct CommandArgs {
    prefix: Arc<[BString]>,
    tail: Vec<BString>,
}

impl CommandArgs {
    /// Make arguments from a shared prefix and the words that follow it.
    #[must_use]
    pub fn shared(prefix: Arc<[BString]>, tail: Vec<BString>) -> Self {
        Self { prefix, tail }
    }

    /// Return the shared prefix, which is empty when no words are shared.
    #[must_use]
    pub fn prefix(&self) -> &Arc<[BString]> {
        &self.prefix
    }

    /// Return the words that follow the shared prefix.
    #[must_use]
    pub fn tail(&self) -> &[BString] {
        &self.tail
    }

    /// Return the number of words.
    #[must_use]
    pub fn len(&self) -> usize {
        self.prefix.len() + self.tail.len()
    }

    /// Return whether there are no words.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.tail.is_empty()
    }

    /// Return the word at `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&BString> {
        match index.checked_sub(self.prefix.len()) {
            Some(offset) => self.tail.get(offset),
            None => self.prefix.get(index),
        }
    }

    /// Return the first word.
    #[must_use]
    pub fn first(&self) -> Option<&BString> {
        self.prefix.first().or_else(|| self.tail.first())
    }

    /// Return the last word.
    #[must_use]
    pub fn last(&self) -> Option<&BString> {
        self.tail.last().or_else(|| self.prefix.last())
    }

    /// Iterate over the words in order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &BString> + Clone + '_ {
        self.prefix.iter().chain(self.tail.iter())
    }

    /// Return the first word and an iterator over the other words.
    pub fn split_first(&self) -> Option<(&BString, impl Iterator<Item = &BString> + Clone + '_)> {
        let first = self.first()?;
        Some((first, self.iter().skip(1)))
    }

    /// Return the words as an array of references when there are exactly `N` words.
    #[must_use]
    pub fn fixed<const N: usize>(&self) -> Option<[&BString; N]> {
        if self.len() != N {
            return None;
        }
        let first = self.first()?;
        Some(std::array::from_fn(|index| {
            self.get(index).unwrap_or(first)
        }))
    }

    /// Return all words as one slice. A command without a shared prefix borrows its words.
    #[must_use]
    pub fn as_slice(&self) -> Cow<'_, [BString]> {
        if self.prefix.is_empty() {
            Cow::Borrowed(self.tail.as_slice())
        } else if self.tail.is_empty() {
            Cow::Borrowed(&*self.prefix)
        } else {
            Cow::Owned(self.to_vec())
        }
    }

    /// Copy all words into a vector.
    #[must_use]
    pub fn to_vec(&self) -> Vec<BString> {
        self.iter().cloned().collect()
    }

    /// Move all words into a vector.
    #[must_use]
    pub fn into_vec(self) -> Vec<BString> {
        if self.prefix.is_empty() {
            return self.tail;
        }
        let mut words = self.prefix.to_vec();
        words.extend(self.tail);
        words
    }

    /// Return the words as one owned vector that the caller can change. Unshare the prefix.
    pub fn make_mut(&mut self) -> &mut Vec<BString> {
        if !self.prefix.is_empty() {
            let mut words = self.prefix.to_vec();
            words.append(&mut self.tail);
            self.tail = words;
            self.prefix = Arc::from([]);
        }
        &mut self.tail
    }

    /// Return whether the words start with `needle`.
    #[must_use]
    pub fn starts_with(&self, needle: &[BString]) -> bool {
        needle.len() <= self.len() && self.iter().zip(needle).all(|(word, other)| word == other)
    }
}

impl PartialEq for CommandArgs {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl From<Vec<BString>> for CommandArgs {
    fn from(tail: Vec<BString>) -> Self {
        Self {
            prefix: Arc::from([]),
            tail,
        }
    }
}

impl FromIterator<BString> for CommandArgs {
    fn from_iter<I: IntoIterator<Item = BString>>(words: I) -> Self {
        words.into_iter().collect::<Vec<_>>().into()
    }
}

impl<'a> IntoIterator for &'a CommandArgs {
    type Item = &'a BString;
    type IntoIter = std::iter::Chain<std::slice::Iter<'a, BString>, std::slice::Iter<'a, BString>>;

    fn into_iter(self) -> Self::IntoIter {
        self.prefix.iter().chain(self.tail.iter())
    }
}

impl PartialEq<[BString]> for CommandArgs {
    fn eq(&self, other: &[BString]) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl PartialEq<Vec<BString>> for CommandArgs {
    fn eq(&self, other: &Vec<BString>) -> bool {
        *self == **other
    }
}

impl<const N: usize> PartialEq<[&str; N]> for CommandArgs {
    fn eq(&self, other: &[&str; N]) -> bool {
        self.len() == N && self.iter().zip(other).all(|(word, text)| word == text)
    }
}

impl<const N: usize> PartialEq<[&str; N]> for &CommandArgs {
    fn eq(&self, other: &[&str; N]) -> bool {
        **self == *other
    }
}

impl<const N: usize> PartialEq<[BString; N]> for &CommandArgs {
    fn eq(&self, other: &[BString; N]) -> bool {
        self.len() == N && self.iter().eq(other.iter())
    }
}

impl PartialEq<CommandArgs> for Vec<BString> {
    fn eq(&self, other: &CommandArgs) -> bool {
        other == self
    }
}

/// How a shell command line follows from its words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellStyle {
    /// Words in POSIX single quotes where needed, which `wefti_base::shell::quote` writes.
    Posix,
    /// Words in Microsoft command-line quotes where needed.
    Windows,
}

impl ShellStyle {
    const ALL: [Self; 2] = [Self::Posix, Self::Windows];

    fn push_word(self, word: &[u8], out: &mut Vec<u8>) {
        match self {
            Self::Posix => out.extend_from_slice(&quote(word)),
            Self::Windows => windows_argument(word, out, false),
        }
    }

    /// Return whether the words in `shell` are exactly these words, quoted in this style
    /// and separated by one space.
    fn renders(self, words: &CommandArgs, shell: &[u8]) -> bool {
        if words.is_empty() {
            return false;
        }
        let mut rest = shell;
        let mut word_text = Vec::new();
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                let Some(next) = rest.strip_prefix(b" ") else {
                    return false;
                };
                rest = next;
            }
            word_text.clear();
            self.push_word(word, &mut word_text);
            let Some(next) = rest.strip_prefix(word_text.as_slice()) else {
                return false;
            };
            rest = next;
        }
        rest.is_empty()
    }

    fn render(self, words: &CommandArgs) -> BString {
        let mut out = Vec::new();
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                out.push(b' ');
            }
            self.push_word(word, &mut out);
        }
        out.into()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ShellText {
    /// The text is stored. An empty text means that the consumer renders the words itself.
    Stored(BString),
    /// The text is the words in this style. It is not stored.
    Derived(ShellStyle),
}

impl Default for ShellText {
    fn default() -> Self {
        Self::Stored(BString::default())
    }
}

/// One process invocation.
#[derive(Clone, Debug, Default)]
pub struct Invocation {
    argv: CommandArgs,
    shell: ShellText,
    /// Working directory (`None` means the build directory).
    pub working_dir: Option<BString>,
    /// Input spans and tool settings for link response files.
    pub link_response: Option<Box<LinkResponse>>,
}

impl Invocation {
    /// Make an invocation from its program and arguments and the command text of the build shell.
    #[must_use]
    pub fn new(argv: Vec<BString>, shell: impl Into<BString>) -> Self {
        Self {
            argv: argv.into(),
            shell: ShellText::Stored(shell.into()),
            working_dir: None,
            link_response: None,
        }
    }

    /// Make an invocation that has arguments and no command text.
    #[must_use]
    pub fn from_argv(argv: Vec<BString>) -> Self {
        Self::new(argv, BString::default())
    }

    /// Make an invocation that has command text and no arguments.
    #[must_use]
    pub fn from_shell(shell: impl Into<BString>) -> Self {
        Self::new(Vec::new(), shell)
    }

    /// Return a copy that runs in `working_dir`.
    #[must_use]
    pub fn in_dir(mut self, working_dir: Option<BString>) -> Self {
        self.working_dir = working_dir;
        self
    }

    /// Return a copy with the link response settings `response`.
    #[must_use]
    pub fn with_link_response(mut self, response: Option<Box<LinkResponse>>) -> Self {
        self.link_response = response;
        self
    }

    /// Return the program and arguments.
    #[must_use]
    pub fn argv(&self) -> &CommandArgs {
        &self.argv
    }

    /// Return the program and arguments for a change. The command text stays as it is now.
    pub fn argv_mut(&mut self) -> &mut Vec<BString> {
        self.store_shell();
        self.argv.make_mut()
    }

    /// Replace the program and arguments. The command text stays as it is now.
    pub fn set_argv(&mut self, argv: impl Into<CommandArgs>) {
        self.store_shell();
        self.argv = argv.into();
    }

    /// Return the command text for the selected build shell.
    ///
    /// An empty text means that the invocation has no command text.
    #[must_use]
    pub fn shell(&self) -> Cow<'_, [u8]> {
        match &self.shell {
            ShellText::Stored(text) => Cow::Borrowed(text.as_slice()),
            ShellText::Derived(style) => Cow::Owned(style.render(&self.argv).into()),
        }
    }

    /// Return a copy of the command text.
    #[must_use]
    pub fn shell_text(&self) -> BString {
        BString::from(self.shell().into_owned())
    }

    /// Return whether the invocation has command text.
    #[must_use]
    pub fn has_shell(&self) -> bool {
        match &self.shell {
            ShellText::Stored(text) => !text.is_empty(),
            ShellText::Derived(_) => true,
        }
    }

    /// Replace the command text.
    pub fn set_shell(&mut self, shell: impl Into<BString>) {
        self.shell = ShellText::Stored(shell.into());
    }

    /// Remove the command text and return it.
    pub fn take_shell(&mut self) -> BString {
        self.store_shell();
        match std::mem::take(&mut self.shell) {
            ShellText::Stored(text) => text,
            ShellText::Derived(_) => BString::default(),
        }
    }

    /// Return whether the command text is not stored and follows from the arguments.
    #[must_use]
    pub fn shell_is_derived(&self) -> bool {
        matches!(self.shell, ShellText::Derived(_))
    }

    /// Share the leading words of this command with other commands of the same group.
    ///
    /// `varies` marks a word that belongs to this command alone. The leading words that
    /// come before the first such word form the prefix. `shared` holds the prefix of the
    /// earlier commands of the group. The words and the command text do not change.
    pub fn share_prefix(
        &mut self,
        shared: &mut Option<Arc<[BString]>>,
        varies: impl Fn(&[u8]) -> bool,
    ) {
        if !self.argv.prefix.is_empty() {
            return;
        }
        const MIN_SHARED_WORDS: usize = 2;
        let words = &self.argv.tail;
        let split = words
            .iter()
            .position(|word| varies(word))
            .unwrap_or(words.len());
        let Some(candidate) = words.get(..split) else {
            return;
        };
        if candidate.len() < MIN_SHARED_WORDS {
            return;
        }
        let prefix = match shared {
            Some(current) if current.len() <= candidate.len() && candidate.starts_with(current) => {
                Arc::clone(current)
            }
            _ => {
                let prefix: Arc<[BString]> = Arc::from(candidate);
                *shared = Some(Arc::clone(&prefix));
                prefix
            }
        };
        self.argv.tail.drain(..prefix.len());
        self.argv.prefix = prefix;
    }

    /// Drop the stored command text when the words give exactly the same bytes.
    pub fn derive_shell(&mut self) {
        let ShellText::Stored(text) = &self.shell else {
            return;
        };
        if text.is_empty() {
            return;
        }
        if let Some(style) = ShellStyle::ALL
            .into_iter()
            .find(|style| style.renders(&self.argv, text))
        {
            self.shell = ShellText::Derived(style);
        }
    }

    fn store_shell(&mut self) {
        if let ShellText::Derived(style) = self.shell {
            self.shell = ShellText::Stored(style.render(&self.argv));
        }
    }
}

impl PartialEq for Invocation {
    fn eq(&self, other: &Self) -> bool {
        self.argv == other.argv
            && self.working_dir == other.working_dir
            && self.link_response == other.link_response
            && self.shell() == other.shell()
    }
}

impl Eq for Invocation {}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<BString> {
        items.iter().copied().map(BString::from).collect()
    }

    fn varies(word: &[u8]) -> bool {
        word.ends_with(b".c")
    }

    #[test]
    fn posix_text_is_derived_and_rendered_again_byte_for_byte() {
        let text = "cc '-DX=a b' -I/inc -c a.c";
        let mut invocation =
            Invocation::new(words(&["cc", "-DX=a b", "-I/inc", "-c", "a.c"]), text);
        invocation.derive_shell();
        assert!(invocation.shell_is_derived());
        assert_eq!(invocation.shell().as_ref(), text.as_bytes());
        assert!(invocation.has_shell());
    }

    #[test]
    fn windows_text_is_derived_and_rendered_again_byte_for_byte() {
        let text = r#"cl.exe "C:/my dir/a.c" /c /DX=1"#;
        let mut invocation =
            Invocation::new(words(&["cl.exe", "C:/my dir/a.c", "/c", "/DX=1"]), text);
        invocation.derive_shell();
        assert!(matches!(
            invocation.shell,
            ShellText::Derived(ShellStyle::Windows)
        ));
        assert_eq!(invocation.shell().as_ref(), text.as_bytes());
    }

    #[test]
    fn text_that_the_words_do_not_reproduce_stays_stored() {
        for text in [
            "cc  -c a.c",
            "cc -DX=\"a b\" -c a.c",
            "cc -c a.c ",
            "sh -c 'cc -c a.c'",
        ] {
            let mut invocation = Invocation::new(words(&["cc", "-DX=a b", "-c", "a.c"]), text);
            invocation.derive_shell();
            assert!(!invocation.shell_is_derived(), "{text}");
            assert_eq!(invocation.shell().as_ref(), text.as_bytes());
        }
        let mut empty = Invocation::from_argv(words(&["cc", "-c"]));
        empty.derive_shell();
        assert!(!empty.shell_is_derived());
        assert!(!empty.has_shell());
    }

    #[test]
    fn steps_of_one_group_share_the_same_prefix_allocation() {
        let mut slot = None;
        let mut steps: Vec<Invocation> = ["a.c", "b.c", "c.c"]
            .into_iter()
            .map(|source| Invocation::from_argv(words(&["cc", "-O2", "-Wall", "-c", source])))
            .collect();
        for step in &mut steps {
            step.share_prefix(&mut slot, varies);
        }
        let prefix = steps[0].argv().prefix().clone();
        assert_eq!(prefix.len(), 4);
        for step in &steps {
            assert!(Arc::ptr_eq(&prefix, step.argv().prefix()));
            assert_eq!(step.argv().tail().len(), 1);
            assert_eq!(step.argv().len(), 5);
        }
        assert_eq!(
            steps[2].argv().to_vec(),
            words(&["cc", "-O2", "-Wall", "-c", "c.c"])
        );
    }

    #[test]
    fn a_step_with_other_leading_words_replaces_the_shared_prefix() {
        let mut slot = None;
        let mut first = Invocation::from_argv(words(&["cc", "-O2", "-c", "a.c"]));
        let mut other = Invocation::from_argv(words(&["cc", "-O3", "-c", "b.c"]));
        first.share_prefix(&mut slot, varies);
        other.share_prefix(&mut slot, varies);
        assert!(!Arc::ptr_eq(first.argv().prefix(), other.argv().prefix()));
        assert_eq!(first.argv().to_vec(), words(&["cc", "-O2", "-c", "a.c"]));
        assert_eq!(other.argv().to_vec(), words(&["cc", "-O3", "-c", "b.c"]));
    }

    #[test]
    fn changing_the_words_keeps_the_command_text_of_a_derived_invocation() {
        let text = "cc -O2 -c a.c";
        let mut slot = None;
        let mut invocation = Invocation::new(words(&["cc", "-O2", "-c", "a.c"]), text);
        invocation.share_prefix(&mut slot, varies);
        invocation.derive_shell();
        assert!(invocation.shell_is_derived());
        invocation.argv_mut().push("extra".into());
        assert!(!invocation.shell_is_derived());
        assert!(invocation.argv().prefix().is_empty());
        assert_eq!(invocation.shell().as_ref(), text.as_bytes());
        assert_eq!(invocation.argv().len(), 5);
    }

    #[test]
    fn invocations_compare_by_content_not_by_representation() {
        let text = "cc -O2 -c a.c";
        let stored = Invocation::new(words(&["cc", "-O2", "-c", "a.c"]), text);
        let mut compact = stored.clone();
        compact.share_prefix(&mut None, varies);
        compact.derive_shell();
        assert!(compact.shell_is_derived());
        assert_eq!(stored, compact);
        assert_ne!(
            stored,
            Invocation::new(words(&["cc", "-O2", "-c", "b.c"]), text)
        );
    }
}
