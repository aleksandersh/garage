use std::fmt;
use std::str::FromStr;

use garage_common::named_enum::{self, NamedEnum, ParseNamedEnumError};
use garage_common::{
    AgentPropertyError, GIT_PROPERTY, ParsePropertyKeyError, PropertyKey, RESERVED_PROPERTY,
    TARGET_WORKTREE_KEY, check_agent_name, is_target_worktree_key,
};

const NAME_KEY: &str = "name";
const TYPE_KEY: &str = "type";
const DESCRIPTION_KEY: &str = "description";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OutputType {
    #[default]
    String,
    Boolean,
    Number,
}

impl NamedEnum for OutputType {
    const ALL: &[Self] = &[Self::String, Self::Boolean, Self::Number];
    const KIND: &str = "type";

    fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Boolean => "boolean",
            Self::Number => "number",
        }
    }
}

impl fmt::Display for OutputType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OutputType {
    type Err = ParseOutputTypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        named_enum::parse_named_enum(s)
    }
}

pub type ParseOutputTypeError = ParseNamedEnumError<OutputType>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputProperty {
    key: PropertyKey,
    output_type: OutputType,
    description: Option<String>,
}

impl OutputProperty {
    pub fn new(key: PropertyKey, output_type: OutputType, description: Option<String>) -> Self {
        Self {
            key,
            output_type,
            description,
        }
    }

    pub fn key(&self) -> &PropertyKey {
        &self.key
    }

    pub fn output_type(&self) -> OutputType {
        self.output_type
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    fn path(&self) -> Vec<&str> {
        self.key
            .parents()
            .iter()
            .map(String::as_str)
            .chain([self.key.name()])
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputPropertyProblem {
    #[error("must be a property name or a table, got {0}")]
    NotNameOrTable(&'static str),
    #[error("name is required")]
    MissingName,
    #[error("name must be a string, got {0}")]
    NameNotString(&'static str),
    #[error("{0}")]
    InvalidName(ParsePropertyKeyError),
    #[error("name '{0}' starts with '{RESERVED_PROPERTY}', which is reserved for Garage")]
    ReservedName(String),
    #[error("name '{0}' starts with '{GIT_PROPERTY}', which may hold only '{TARGET_WORKTREE_KEY}'")]
    GitName(String),
    #[error("'{TARGET_WORKTREE_KEY}' must have type 'string', got '{0}'")]
    TargetWorktreeType(OutputType),
    #[error("{0}")]
    AgentName(AgentPropertyError),
    #[error("'{name}' must have type 'string', got '{output_type}'")]
    AgentSettingType {
        name: String,
        output_type: OutputType,
    },
    #[error("type must be a string, got {0}")]
    TypeNotString(&'static str),
    #[error("{0}")]
    UnknownType(ParseOutputTypeError),
    #[error("description must be a string, got {0}")]
    DescriptionNotString(&'static str),
    #[error("unknown key '{0}', expected name, type or description")]
    UnknownKey(String),
    #[error("name '{name}' is already declared by output property #{first}")]
    Duplicate { name: String, first: usize },
    #[error(
        "name '{name}' conflicts with '{other}' of output property #{position}: a property cannot hold both a value and nested properties"
    )]
    Conflict {
        name: String,
        other: String,
        position: usize,
    },
}

type Problems = Vec<(usize, OutputPropertyProblem)>;

pub fn parse(entries: &[toml::Value]) -> (Vec<OutputProperty>, Problems) {
    let mut problems = Vec::new();
    let mut parsed: Vec<(usize, OutputProperty)> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let position = index + 1;
        match parse_entry(entry) {
            Ok(property) => {
                if let Some(problem) = clash(&parsed, &property) {
                    problems.push((position, problem));
                }
                parsed.push((position, property));
            }
            Err(entry_problems) => {
                problems.extend(
                    entry_problems
                        .into_iter()
                        .map(|problem| (position, problem)),
                );
            }
        }
    }
    let properties = parsed.into_iter().map(|(_, property)| property).collect();
    (properties, problems)
}

fn parse_entry(entry: &toml::Value) -> Result<OutputProperty, Vec<OutputPropertyProblem>> {
    let property = parse_declaration(entry)?;
    if property.output_type == OutputType::String {
        return Ok(property);
    }
    if is_target_worktree_key(&property.key) {
        return Err(vec![OutputPropertyProblem::TargetWorktreeType(
            property.output_type,
        )]);
    }
    if check_agent_name(&property.key) == Ok(true) {
        return Err(vec![OutputPropertyProblem::AgentSettingType {
            name: property.key.to_string(),
            output_type: property.output_type,
        }]);
    }
    Ok(property)
}

fn parse_declaration(entry: &toml::Value) -> Result<OutputProperty, Vec<OutputPropertyProblem>> {
    match entry {
        toml::Value::String(name) => parse_name(name)
            .map(|key| OutputProperty::new(key, OutputType::default(), None))
            .map_err(|problem| vec![problem]),
        toml::Value::Table(table) => parse_table(table),
        other => Err(vec![OutputPropertyProblem::NotNameOrTable(
            other.type_str(),
        )]),
    }
}

fn parse_table(table: &toml::Table) -> Result<OutputProperty, Vec<OutputPropertyProblem>> {
    let mut problems: Vec<OutputPropertyProblem> = table
        .keys()
        .filter(|key| ![NAME_KEY, TYPE_KEY, DESCRIPTION_KEY].contains(&key.as_str()))
        .map(|key| OutputPropertyProblem::UnknownKey(key.clone()))
        .collect();
    let key = match table.get(NAME_KEY) {
        None => Err(OutputPropertyProblem::MissingName),
        Some(toml::Value::String(name)) => parse_name(name),
        Some(other) => Err(OutputPropertyProblem::NameNotString(other.type_str())),
    };
    let output_type = match table.get(TYPE_KEY) {
        None => Ok(OutputType::default()),
        Some(toml::Value::String(text)) => text.parse().map_err(OutputPropertyProblem::UnknownType),
        Some(other) => Err(OutputPropertyProblem::TypeNotString(other.type_str())),
    };
    let description = match table.get(DESCRIPTION_KEY) {
        None => Ok(None),
        Some(toml::Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(OutputPropertyProblem::DescriptionNotString(
            other.type_str(),
        )),
    };
    match (key, output_type, description) {
        (Ok(key), Ok(output_type), Ok(description)) if problems.is_empty() => {
            Ok(OutputProperty::new(key, output_type, description))
        }
        (key, output_type, description) => {
            problems.extend(key.err());
            problems.extend(output_type.err());
            problems.extend(description.err());
            Err(problems)
        }
    }
}

fn parse_name(name: &str) -> Result<PropertyKey, OutputPropertyProblem> {
    let key: PropertyKey = name.parse().map_err(OutputPropertyProblem::InvalidName)?;
    if key.is_reserved() {
        return Err(OutputPropertyProblem::ReservedName(name.to_owned()));
    }
    if key.top_level() == GIT_PROPERTY && !is_target_worktree_key(&key) {
        return Err(OutputPropertyProblem::GitName(name.to_owned()));
    }
    check_agent_name(&key).map_err(OutputPropertyProblem::AgentName)?;
    Ok(key)
}

fn clash(
    earlier: &[(usize, OutputProperty)],
    property: &OutputProperty,
) -> Option<OutputPropertyProblem> {
    let path = property.path();
    earlier.iter().find_map(|(position, other)| {
        let other_path = other.path();
        if other_path == path {
            Some(OutputPropertyProblem::Duplicate {
                name: property.key.to_string(),
                first: *position,
            })
        } else if other_path.starts_with(&path) || path.starts_with(&other_path) {
            Some(OutputPropertyProblem::Conflict {
                name: property.key.to_string(),
                other: other.key.to_string(),
                position: *position,
            })
        } else {
            None
        }
    })
}
