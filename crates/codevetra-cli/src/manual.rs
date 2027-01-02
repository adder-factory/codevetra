//! A single section 1 page for the whole public tree. Separate pages would
//! leave dangling subcommand links for installations with just codevetra.1.
use clap::Command;
use clap_mangen::{
    Man,
    roff::{Roff, bold, roman},
};

pub(super) fn render(mut command: Command) -> Result<String, String> {
    command.build();
    // Keep the title first for man-page discovery.
    let mut page = Roff::new()
        .control(
            "TH",
            [
                "CODEVETRA",
                "1",
                release_date(),
                concat!("codevetra ", env!("CARGO_PKG_VERSION")),
                "User Commands",
            ],
        )
        .to_roff()
        .into_bytes();
    write_page(command, &mut page).map_err(|_| "could not generate manual page")?;
    String::from_utf8(page).map_err(|_| "manual page was not UTF-8".to_owned())
}

fn release_date() -> &'static str {
    // An unpublished version has no date. Quote the empty roff field so the
    // version and manual name stay in their assigned columns.
    const ROW: &str = concat!("| [v", env!("CARGO_PKG_VERSION"), "](");
    include_str!("../../../docs/RELEASES.md")
        .lines()
        .find(|line| line.starts_with(ROW))
        .and_then(|line| line.split('|').nth(2))
        .map(str::trim)
        .filter(|date| !date.is_empty())
        .unwrap_or("\"\"")
}

fn write_page(command: Command, page: &mut Vec<u8>) -> std::io::Result<()> {
    let mut sections = Roff::new();
    sections.control("SH", ["COMMANDS"]);
    sections.text([roman(
        "Run a command with --help for argument values, defaults and bounds.",
    )]);
    append_commands(&mut sections, &command);
    sections.control("SH", ["EXIT STATUS"]);
    for (code, meaning) in crate::error_codes::EXIT_STATUSES {
        sections
            .control("TP", [])
            .text([bold(code.to_string())])
            .text([roman(meaning)]);
    }
    let man = Man::new(command);
    man.render_name_section(page)?;
    man.render_synopsis_section(page)?;
    man.render_description_section(page)?;
    man.render_options_section(page)?;
    sections.to_writer(page)
}

fn append_commands(page: &mut Roff, parent: &Command) {
    for command in parent
        .get_subcommands()
        .filter(|child| !child.is_hide_set() && child.get_name() != "help")
    {
        let name = command.get_bin_name().unwrap_or_else(|| command.get_name());
        page.control("SS", [name]);
        if let Some(summary) = command.get_about() {
            page.text([roman(summary.to_string())]);
        }
        for alias in command.get_visible_aliases() {
            page.text([roman(format!("Also available as {alias}."))]);
        }
        if let Some(example) = command.get_after_long_help() {
            for line in example.to_string().lines().skip(1) {
                page.control("PP", []).text([bold(line.trim())]);
            }
        }
        let options = command
            .get_arguments()
            .filter(|arg| !arg.is_hide_set() && !arg.is_global_set() && arg.get_id() != "help");
        for arg in options {
            append_option(page, arg);
        }
        append_commands(page, command);
    }
}

fn append_option(page: &mut Roff, arg: &clap::Arg) {
    page.control("TP", []).text([bold(option_label(arg))]);
    if let Some(help) = arg.get_help() {
        page.text([roman(help.to_string())]);
    }
    let values = arg.get_possible_values();
    if !values.is_empty() {
        let choices = values
            .iter()
            .filter(|v| !v.is_hide_set())
            .map(clap::builder::PossibleValue::get_name)
            .collect::<Vec<_>>();
        page.text([roman(format!("Choices include {}.", choices.join(", ")))]);
    }
}

fn option_label(arg: &clap::Arg) -> String {
    // Keep clap's syntax for positional arguments, value names and repetition.
    let label = arg.to_string();
    let Some(primary) = arg
        .get_long()
        .map(|name| format!("--{name}"))
        .or_else(|| arg.get_short().map(|name| format!("-{name}")))
    else {
        return label;
    };
    let shorts = arg
        .get_short()
        .into_iter()
        .chain(arg.get_visible_short_aliases().unwrap_or_default());
    let longs = arg
        .get_long()
        .into_iter()
        .chain(arg.get_visible_aliases().unwrap_or_default());
    let names = shorts
        .map(|name| format!("-{name}"))
        .chain(longs.map(|name| format!("--{name}")))
        .collect::<Vec<_>>();
    label.replacen(&primary, &names.join(", "), 1)
}
