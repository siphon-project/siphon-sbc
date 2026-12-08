//! The command line, parsed by hand: a handful of subcommands and options do not need a parser crate.

use std::fmt;
use std::path::PathBuf;

/// Printed for `--help` and after a usage error.
pub const USAGE: &str = "usage:
  siphon-sbc serve --config <path>         run the controller and its API
  siphon-sbc migrate --config <path>       bring the database schema up to this release, then exit
  siphon-sbc check-config --config <path>  read and validate the configuration, then exit
  siphon-sbc tenant create --config <path> --slug <slug> --name <name>
                                           create a tenant, active
  siphon-sbc tenant list --config <path>   list every tenant
  siphon-sbc tenant suspend --config <path> <slug>
                                           take a tenant out of service
  siphon-sbc tenant activate --config <path> <slug>
                                           put a tenant back in service
  siphon-sbc --version                     print the release";

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve {
        config: PathBuf,
    },
    Migrate {
        config: PathBuf,
    },
    CheckConfig {
        config: PathBuf,
    },
    TenantCreate {
        config: PathBuf,
        slug: String,
        name: String,
    },
    TenantList {
        config: PathBuf,
    },
    TenantSuspend {
        config: PathBuf,
        slug: String,
    },
    TenantActivate {
        config: PathBuf,
        slug: String,
    },
    Version,
}

impl Command {
    /// Whether this is an administrative command a person runs and reads the result of, as opposed
    /// to the long-running controller and its checks: its error goes to standard error as plain text.
    pub fn is_tenant_command(&self) -> bool {
        matches!(
            self,
            Self::TenantCreate { .. }
                | Self::TenantList { .. }
                | Self::TenantSuspend { .. }
                | Self::TenantActivate { .. }
        )
    }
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
    /// A required option or argument of a command is absent: `tenant create` needs `--slug`.
    Missing {
        command: &'static str,
        what: &'static str,
    },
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
            Self::Missing { command, what } => write!(formatter, "{command} needs {what}"),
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
            "tenant" => parse_tenant(rest),
            other => Err(ParseError::UnknownCommand(other.to_owned())),
        }
    }
}

fn parse_tenant(rest: &[String]) -> Result<Command, ParseError> {
    let Some((action, rest)) = rest.split_first() else {
        return Err(ParseError::Missing {
            command: "tenant",
            what: "create, list, suspend or activate",
        });
    };
    let command: &'static str = match action.as_str() {
        "create" => "tenant create",
        "list" => "tenant list",
        "suspend" => "tenant suspend",
        "activate" => "tenant activate",
        other => return Err(ParseError::UnknownCommand(format!("tenant {other}"))),
    };
    let options = tenant_options(rest)?;
    let config = options.config.ok_or(ParseError::MissingConfig(command))?;
    match action.as_str() {
        "create" => {
            reject_positional(&options.positional)?;
            let slug = options.slug.ok_or(ParseError::Missing {
                command,
                what: "--slug <slug>",
            })?;
            let name = options.name.ok_or(ParseError::Missing {
                command,
                what: "--name <name>",
            })?;
            Ok(Command::TenantCreate { config, slug, name })
        }
        "list" => {
            reject_positional(&options.positional)?;
            reject_create_options(options.slug.as_ref(), options.name.as_ref())?;
            Ok(Command::TenantList { config })
        }
        _ => {
            reject_create_options(options.slug.as_ref(), options.name.as_ref())?;
            let slug = single_slug(command, options.positional)?;
            if action == "suspend" {
                Ok(Command::TenantSuspend { config, slug })
            } else {
                Ok(Command::TenantActivate { config, slug })
            }
        }
    }
}

#[derive(Default)]
struct TenantOptions {
    config: Option<PathBuf>,
    slug: Option<String>,
    name: Option<String>,
    positional: Vec<String>,
}

/// `--config`, `--slug` and `--name`, each as `--option value` or `--option=value`, and the bare
/// arguments between them.
fn tenant_options(rest: &[String]) -> Result<TenantOptions, ParseError> {
    let mut options = TenantOptions::default();
    let mut arguments = rest.iter();
    while let Some(argument) = arguments.next() {
        let (name, inline) = match argument.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (argument.as_str(), None),
        };
        if !matches!(name, "--config" | "--slug" | "--name") {
            if argument.starts_with("--") {
                return Err(ParseError::Unexpected(argument.clone()));
            }
            options.positional.push(argument.clone());
            continue;
        }
        let value = match inline {
            Some(value) => value.to_owned(),
            None => arguments
                .next()
                .ok_or_else(|| ParseError::MissingValue(name.to_owned()))?
                .clone(),
        };
        if value.is_empty() {
            return Err(ParseError::MissingValue(name.to_owned()));
        }
        match name {
            "--config" => options.config = Some(PathBuf::from(value)),
            "--slug" => options.slug = Some(value),
            _ => options.name = Some(value),
        }
    }
    Ok(options)
}

fn reject_positional(positional: &[String]) -> Result<(), ParseError> {
    match positional.first() {
        Some(argument) => Err(ParseError::Unexpected(argument.clone())),
        None => Ok(()),
    }
}

/// `--slug` and `--name` belong to `tenant create` alone; `suspend` and `activate` take the slug bare.
fn reject_create_options(slug: Option<&String>, name: Option<&String>) -> Result<(), ParseError> {
    if slug.is_some() {
        return Err(ParseError::Unexpected("--slug".to_owned()));
    }
    if name.is_some() {
        return Err(ParseError::Unexpected("--name".to_owned()));
    }
    Ok(())
}

fn single_slug(command: &'static str, positional: Vec<String>) -> Result<String, ParseError> {
    let mut positional = positional.into_iter();
    let slug = positional.next().ok_or(ParseError::Missing {
        command,
        what: "a <slug>",
    })?;
    match positional.next() {
        Some(extra) => Err(ParseError::Unexpected(extra)),
        None => Ok(slug),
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

    fn parse_words(words: &[&str]) -> Result<Command, ParseError> {
        let arguments: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        Command::parse(&arguments)
    }

    #[test]
    fn tenant_create_takes_config_slug_and_a_name_with_spaces() {
        assert_eq!(
            parse_words(&[
                "tenant",
                "create",
                "--config",
                "c.yaml",
                "--slug",
                "acme",
                "--name",
                "Acme Voice Ltd",
            ]),
            Ok(Command::TenantCreate {
                config: PathBuf::from("c.yaml"),
                slug: "acme".into(),
                name: "Acme Voice Ltd".into(),
            })
        );
        // The `--option=value` form, in another order.
        assert_eq!(
            parse_words(&[
                "tenant",
                "create",
                "--name=Acme",
                "--slug=acme",
                "--config=c.yaml"
            ]),
            Ok(Command::TenantCreate {
                config: PathBuf::from("c.yaml"),
                slug: "acme".into(),
                name: "Acme".into(),
            })
        );
    }

    #[test]
    fn tenant_create_refuses_what_it_lacks() {
        assert_eq!(
            parse("tenant create --config c.yaml --name x"),
            Err(ParseError::Missing {
                command: "tenant create",
                what: "--slug <slug>"
            })
        );
        assert_eq!(
            parse("tenant create --config c.yaml --slug x"),
            Err(ParseError::Missing {
                command: "tenant create",
                what: "--name <name>"
            })
        );
        assert_eq!(
            parse("tenant create --slug x --name y"),
            Err(ParseError::MissingConfig("tenant create"))
        );
        assert_eq!(
            parse("tenant create --config c.yaml --slug"),
            Err(ParseError::MissingValue("--slug".into()))
        );
        assert_eq!(
            parse("tenant create --config c.yaml --slug= --name y"),
            Err(ParseError::MissingValue("--slug".into()))
        );
        assert_eq!(
            parse("tenant create --config c.yaml --slug x --name y extra"),
            Err(ParseError::Unexpected("extra".into()))
        );
    }

    #[test]
    fn tenant_list_suspend_and_activate() {
        let config = PathBuf::from("c.yaml");
        assert_eq!(
            parse("tenant list --config c.yaml"),
            Ok(Command::TenantList {
                config: config.clone()
            })
        );
        assert_eq!(
            parse("tenant suspend --config c.yaml acme"),
            Ok(Command::TenantSuspend {
                config: config.clone(),
                slug: "acme".into()
            })
        );
        // The slug may come before the option.
        assert_eq!(
            parse("tenant activate acme --config c.yaml"),
            Ok(Command::TenantActivate {
                config,
                slug: "acme".into()
            })
        );
    }

    #[test]
    fn tenant_commands_refuse_misplaced_input() {
        assert_eq!(
            parse("tenant suspend --config c.yaml"),
            Err(ParseError::Missing {
                command: "tenant suspend",
                what: "a <slug>"
            })
        );
        assert_eq!(
            parse("tenant suspend --config c.yaml a b"),
            Err(ParseError::Unexpected("b".into()))
        );
        assert_eq!(
            parse("tenant suspend --config c.yaml --slug a"),
            Err(ParseError::Unexpected("--slug".into()))
        );
        assert_eq!(
            parse("tenant list --config c.yaml acme"),
            Err(ParseError::Unexpected("acme".into()))
        );
        assert_eq!(
            parse("tenant list --config c.yaml --verbose"),
            Err(ParseError::Unexpected("--verbose".into()))
        );
        assert_eq!(
            parse("tenant"),
            Err(ParseError::Missing {
                command: "tenant",
                what: "create, list, suspend or activate"
            })
        );
        assert_eq!(
            parse("tenant delete --config c.yaml acme"),
            Err(ParseError::UnknownCommand("tenant delete".into()))
        );
    }

    #[test]
    fn only_tenant_commands_are_administrative() {
        assert!(
            parse("tenant list --config c.yaml")
                .expect("valid")
                .is_tenant_command()
        );
        assert!(
            !parse("serve --config c.yaml")
                .expect("valid")
                .is_tenant_command()
        );
    }
}
