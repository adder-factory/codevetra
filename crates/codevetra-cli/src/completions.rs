use std::{collections::BTreeSet, ffi::OsString};

use clap::{Command, ValueEnum};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

pub(super) fn render_script(shell: CompletionShell) -> &'static str {
    match shell {
        CompletionShell::Bash => {
            r#"# codevetra shell completion for bash
_codevetra_completion() {
  local candidate
  local -a words
  words=("${COMP_WORDS[@]:1:COMP_CWORD}")
  # Bash normally splits --option=value at the equals sign.
  if [[ $COMP_CWORD -gt 1 && ${COMP_WORDS[COMP_CWORD-1]} == = ]]; then
    words=("${COMP_WORDS[@]:1:COMP_CWORD-2}" "${COMP_WORDS[COMP_CWORD]}")
  elif [[ ${COMP_WORDS[COMP_CWORD]} == = ]]; then
    words=("${COMP_WORDS[@]:1:COMP_CWORD-1}" "")
  fi
  COMPREPLY=()
  while IFS= read -r candidate; do
    COMPREPLY+=("$candidate")
  done < <(command codevetra __complete -- "${words[@]}" 2>/dev/null)
}
complete -o default -F _codevetra_completion codevetra
"#
        }
        CompletionShell::Zsh => {
            r#"#compdef codevetra
_codevetra_completion() {
  local -a completions
  local candidate
  while IFS= read -r candidate; do
    completions+=("$candidate")
  done < <(command codevetra __complete -- "${words[@]:1:$((CURRENT-2))}" "$PREFIX" 2>/dev/null)
  compadd -- "${completions[@]}"
}
if [[ -n ${CURRENT-} ]]; then
  _codevetra_completion "$@"
else
  compdef _codevetra_completion codevetra
fi
"#
        }
        CompletionShell::Fish => {
            r#"# codevetra shell completion for fish
function __codevetra_complete
  set -l tokens (commandline -opc)
  set -e tokens[1]
  set -l word (commandline -ct)
  command codevetra __complete -- $tokens "$word" 2>/dev/null
end
complete -c codevetra -f -a "(__codevetra_complete)"
"#
        }
        CompletionShell::Powershell => {
            r"# codevetra shell completion for PowerShell
Register-ArgumentCompleter -Native -CommandName codevetra -ScriptBlock {
  param($wordToComplete, $commandAst, $cursorPosition)
  $start = $cursorPosition - $wordToComplete.Length
  $words = @($commandAst.CommandElements | Select-Object -Skip 1 |
    Where-Object { $_.Extent.EndOffset -le $start } | ForEach-Object { $_.Extent.Text })
  if ($wordToComplete.Length -eq 0) {
    $completions = & codevetra __complete --new-word -- @words 2>$null
  } else {
    $completions = & codevetra __complete -- @words $wordToComplete 2>$null
  }
  foreach ($completion in $completions) {
    [System.Management.Automation.CompletionResult]::new($completion, $completion, 'ParameterValue', $completion)
  }
}
"
        }
    }
}

// Leave filesystem completion to the shell. Even an absolute path in an
// unfinished argument must not cause an unbounded directory scan.
fn command_only(command: Command) -> Command {
    command
        .disable_help_subcommand(true)
        .mut_args(|arg| {
            if arg.get_action().takes_values() {
                arg.value_hint(clap::ValueHint::Other)
            } else {
                arg
            }
        })
        .mut_subcommands(command_only)
}

pub(super) fn complete(command: Command, words: &[String]) -> Vec<String> {
    let mut args = vec![OsString::from("codevetra")];
    let words = words
        .strip_prefix(&["codevetra".to_owned()])
        .unwrap_or(words);
    args.extend(words.iter().map(OsString::from));
    if words.is_empty() {
        args.push(OsString::new());
    }
    let index = args.len().saturating_sub(1);
    let mut command = command_only(command);
    let Ok(candidates) = clap_complete::engine::complete(&mut command, args, index, None) else {
        return Vec::new();
    };
    let mut names = candidates
        .iter()
        .filter(|candidate| !candidate.is_hide_set())
        .filter_map(|candidate| candidate.get_value().to_str())
        .collect::<BTreeSet<_>>();
    // The engine deduplicates command aliases by ID, sometimes keeping only
    // the alias. Offer every matching public spelling at a command boundary.
    let previous = words
        .get(..words.len().saturating_sub(1))
        .unwrap_or_default();
    let mut path = previous
        .iter()
        .filter(|word| *word != "--no-color")
        .peekable();
    // clap's generated help command mirrors the root but is disabled on this tree.
    path.next_if(|word| *word == "help");
    if let Some(parent) = path.try_fold(&command, |cmd, word| cmd.find_subcommand(word)) {
        let prefix = words.last().map_or("", String::as_str);
        names.extend(
            parent
                .get_subcommands()
                .filter(|child| !child.is_hide_set())
                .flat_map(Command::get_name_and_visible_aliases)
                .filter(|name| name.starts_with(prefix)),
        );
    }
    names.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Arg, Command};

    #[test]
    fn dynamic_completion_routes_subcommands_options_and_enum_values() {
        let command = Command::new("codevetra").subcommand(
            Command::new("find").arg(Arg::new("by").long("by").value_parser(["name", "content"])),
        );
        assert_eq!(
            complete(command.clone(), &[String::new()]),
            vec!["--help", "find"]
        );
        assert_eq!(
            complete(command.clone(), &["find".to_owned(), "--b".to_owned()]),
            vec!["--by"]
        );
        assert_eq!(
            complete(
                command,
                &["find".to_owned(), "--by".to_owned(), "n".to_owned()]
            ),
            vec!["name"]
        );
    }
}
