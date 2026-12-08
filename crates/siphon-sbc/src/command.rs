//! The command line, parsed by hand: three subcommands and one option do not need a parser crate.

use std::fmt;
use std::path::PathBuf;

/// Printed for `--help` and after a usage error.
pub const USAGE: &str = "usage:
  siphon-sbc serve --config <path>         run the controller and its API
  siphon-sbc migrate --config <path>       bring the database schema up to this release, then exit
  siphon-sbc check-config --config <path>  read and validate the configuration, then exit
  siphon-sbc --version                     print the release";

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve { config: PathBuf },
    Migrate { config: PathBuf },
    CheckConfig { config: PathBuf },
    Version,
}

/// Why the command line was not understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// `--help` or `-h`: not an error, but nothing to run.
    Help,
    NoCommand,
    UnknownCommand(String),
    MissingConfig(&'static str),
    MissingValue(String),
    Unexpected(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Help => formatter.write_str("help requested"),
            Self::NoCommand => formatter.write_str("no command given"),
            Self::UnknownCommand(command) => write!(formatter, "unknown command {command:?}"),
            Self::MissingConfig(command) => write!(formatter, "{command} needs --config <path>"),
            Self::MissingValue(option) => write!(formatter, "{option} needs a value"),
            Self::Unexpected(argument) => write!(formatter, "unexpected argument {argument:?}"),
        }
    }
}

impl Command {
    /// Parse the arguments after the program name.
    pub fn parse(arguments: &[String]) -> Result<Self, ParseError> {
        if arguments
            .iter()
            .any(|argument| argument == "--help" || argument == "-h")
        {
            return Err(ParseError::Help);
        }
        let Some((command, rest)) = arguments.split_first() else {
            return Err(ParseError::NoCommand);
        };
        match command.as_str() {
            "--version" | "-V" => match rest.first() {
                None => Ok(Self::Version),
                Some(argument) => Err(ParseError::Unexpected(argument.clone())),
            },
            "serve" => Ok(Self::Serve {
                config: config_option("serve", rest)?,
            }),
            "migrate" => Ok(Self::Migrate {
                config: config_option("migrate", rest)?,
            }),
            "check-config" => Ok(Self::CheckConfig {
                config: config_option("check-config", rest)?,
            }),
            other => Err(ParseError::UnknownCommand(other.to_owned())),
        }
    }
}

fn config_option(command: &'static str, rest: &[String]) -> Result<PathBuf, ParseError> {
    let mut config = None;
    let mut arguments = rest.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--config" {
            let value = arguments
                .next()
                .ok_or_else(|| ParseError::MissingValue(argument.clone()))?;
            config = Some(PathBuf::from(value));
        } else if let Some(value) = argument.strip_prefix("--config=") {
            if value.is_empty() {
                return Err(ParseError::MissingValue("--config".to_owned()));
            }
            config = Some(PathBuf::from(value));
        } else {
            return Err(ParseError::Unexpected(argument.clone()));
        }
    }
    config.ok_or(ParseError::MissingConfig(command))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Command, ParseError> {
        let arguments: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        Command::parse(&arguments)
    }

    #[test]
    fn each_command_takes_its_config_path() {
        let path = PathBuf::from("/etc/siphon-sbc/config.yaml");
        assert_eq!(
            parse("serve --config /etc/siphon-sbc/config.yaml"),
            Ok(Command::Serve {
                config: path.clone()
            })
        );
        assert_eq!(
            parse("migrate --config=/etc/siphon-sbc/config.yaml"),
            Ok(Command::Migrate {
                config: path.clone()
            })
        );
        assert_eq!(
            parse("check-config --config /etc/siphon-sbc/config.yaml"),
            Ok(Command::CheckConfig { config: path })
        );
        assert_eq!(parse("--version"), Ok(Command::Version));
    }

    #[test]
    fn a_command_without_its_config_is_refused() {
        assert_eq!(parse("serve"), Err(ParseError::MissingConfig("serve")));
        assert_eq!(
            parse("migrate --config"),
            Err(ParseError::MissingValue("--config".into()))
        );
        assert_eq!(
            parse("serve --config="),
            Err(ParseError::MissingValue("--config".into()))
        );
    }

    #[test]
    fn unknown_input_is_named_in_the_error() {
        assert_eq!(parse(""), Err(ParseError::NoCommand));
        assert_eq!(
            parse("start --config x"),
            Err(ParseError::UnknownCommand("start".into()))
        );
        assert_eq!(
            parse("serve --config x --verbose"),
            Err(ParseError::Unexpected("--verbose".into()))
        );
        assert_eq!(
            parse("--version now"),
            Err(ParseError::Unexpected("now".into()))
        );
    }

    #[test]
    fn help_wins_wherever_it_appears() {
        assert_eq!(parse("--help"), Err(ParseError::Help));
        assert_eq!(parse("serve --config x -h"), Err(ParseError::Help));
    }
}
