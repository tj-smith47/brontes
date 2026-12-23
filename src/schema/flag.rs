//! `clap::Arg` → JSON Schema property mapping.
//!
//! Iterates over a `clap::Command`'s argument list, applies local-before-inherited
//! dedup, excludes hidden flags, and produces a `(properties, required)`
//! pair ready to splice into the per-tool input schema.

use std::collections::{BTreeMap, HashSet};

use clap::{Arg, ArgAction, Command};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::schema::types::{SchemaType, known_type_classifications};
use crate::selector::FlagMatcher;

/// How a flag's JSON value lowers into argv.
///
/// Derived from the `clap::ArgAction`, never from the advertised JSON Schema
/// type: `Config::flag_type_override` changes what the model is told, while
/// this decides what the CLI is actually handed, and the two must not be
/// conflated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagRender {
    /// `--name VALUE`, repeated once per element for an array value.
    Value,
    /// `--name` when the value is `true`, omitted when `false`.
    Boolean,
    /// `--name` repeated N times for the integer N (`ArgAction::Count`).
    ///
    /// A `Count` arg parses with `num_args(0)`, so the otherwise-natural
    /// `--name N` form is rejected by clap outright.
    Count,
}

/// What brontes knows about one exposed flag beyond its JSON Schema.
#[derive(Debug, Clone)]
pub struct FlagSpec {
    /// How to turn this flag's JSON value into argv tokens.
    pub render: FlagRender,
    /// The argv token clap accepts for this flag: `--long`, or `-s` for a flag
    /// that has only a short form.
    pub token: String,
}

/// The per-tool flag information: the JSON Schema clients see, plus the execution
/// metadata brontes needs when a call arrives.
#[derive(Debug, Default)]
pub struct FlagsSchema {
    /// `flags.properties` for the tool's input schema.
    pub properties: Map<String, Value>,
    /// `flags.required` entries.
    pub required: Vec<String>,
    /// Execution metadata keyed by flag name, ordered for determinism.
    pub specs: BTreeMap<String, FlagSpec>,
}

/// The name a flag goes by in a tool's input schema: the spelling `--help`
/// shows, without the dashes.
///
/// That is the long name, or the short letter for a flag that has only a
/// short form. A derive field `state_dir` has the clap id `state_dir` and the
/// long name `state-dir`; the schema key is `state-dir`, the one spelling the
/// CLI accepts. An arg with neither (a positional) falls back to its id.
#[must_use]
pub fn flag_name(arg: &Arg) -> String {
    match (arg.get_long(), arg.get_short()) {
        (Some(long), _) => long.to_owned(),
        (None, Some(short)) => short.to_string(),
        (None, None) => arg.get_id().as_str().to_owned(),
    }
}

/// Whether `name` refers to `arg`, by its schema name ([`flag_name`]) or by
/// its clap id.
///
/// Everything a developer writes to point at a flag — `Config` keys, the
/// `allow_flags` / `exclude_flags` selectors — goes through this, so both
/// spellings keep working. A tool call is stricter: it must use the schema name.
#[must_use]
pub fn names_flag(arg: &Arg, name: &str) -> bool {
    arg.get_id().as_str() == name || flag_name(arg) == name
}

/// The argv token for `arg`: `--long`, or `-s` when it has only a short form.
fn flag_token(arg: &Arg) -> String {
    match (arg.get_long(), arg.get_short()) {
        (None, Some(short)) => format!("-{short}"),
        _ => format!("--{}", flag_name(arg)),
    }
}

/// Classify how `arg` must be rendered into argv.
fn render_kind(arg: &Arg) -> FlagRender {
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => FlagRender::Boolean,
        ArgAction::Count => FlagRender::Count,
        _ => FlagRender::Value,
    }
}

/// Iterate over `cmd`'s args (local first, inherited second; dedup by id) and
/// build a `(properties_map, required_list)` ready to splice into the
/// tool's input schema.
///
/// Hidden args are skipped. Args matching a key in `cfg.flag_schemas`
/// use the user-supplied override wholesale and skip the auto extraction.
///
/// `local_flag` and `inherited_flag` are optional [`FlagMatcher`] closures
/// sourced from the first-match-wins selector that claimed this command.
/// When `Some`, each arg is passed to the matcher before inclusion; `false`
/// means the flag is omitted from the schema.  When `None` all flags pass.
pub fn build_flags_schema(
    cmd: &Command,
    cfg: &Config,
    cmd_path: &str,
    local_flag: Option<&FlagMatcher>,
    inherited_flag: Option<&FlagMatcher>,
) -> FlagsSchema {
    let mut out = FlagsSchema::default();

    // Collect local arg ids for dedup.
    let local_ids: HashSet<&str> = cmd
        .get_arguments()
        .filter(|a| !a.is_global_set())
        .map(|a| a.get_id().as_str())
        .collect();

    // Process local args first.
    for arg in cmd.get_arguments().filter(|a| !a.is_global_set()) {
        if local_flag.is_some_and(|m| !m(arg)) {
            continue;
        }
        process_arg(arg, cfg, cmd_path, &mut out);
    }

    // Process inherited (global) args, skipping any whose id was already
    // covered by a local arg.
    for arg in cmd.get_arguments().filter(|a| a.is_global_set()) {
        if local_ids.contains(arg.get_id().as_str()) {
            continue; // local won
        }
        if inherited_flag.is_some_and(|m| !m(arg)) {
            continue;
        }
        process_arg(arg, cfg, cmd_path, &mut out);
    }

    out
}

/// Process a single [`Arg`], inserting into `properties` and `required`.
///
/// Skips hidden args, clap's auto-injected `help` / `version` ids, and
/// positional args (those have neither `long` nor `short` set, and are
/// reported through `properties.args`). Applies a wholesale `flag_schemas`
/// override when present; otherwise auto-extracts type, description,
/// defaults, and enum.
fn process_arg(arg: &Arg, cfg: &Config, cmd_path: &str, out: &mut FlagsSchema) {
    if arg.is_hide_set() {
        return;
    }

    // clap auto-injects `--help` on every command and `--version` on the
    // root when `Command::version(...)` is set. Those are runtime-only
    // behaviors of the CLI, not part of the tool surface contract; the MCP
    // client never invokes them via the tool call. Filter them out.
    let id = arg.get_id().as_str();
    if id == "help" || id == "version" {
        return;
    }

    // Positional args (no `long` and no `short`) belong in
    // `properties.args` — the string-array positional surface — not in
    // `properties.flags.properties.<name>`. Skip them here so they only
    // appear once, via `args_description`.
    if arg.is_positional() {
        return;
    }

    let name = flag_name(arg);

    // A long name and another flag's short letter can spell the same key
    // (`--c` and `-c`); clap allows it. The first one keeps the key, since a
    // second insert would silently redirect calls to a different flag.
    if out.specs.contains_key(&name) {
        tracing::warn!(
            target: "brontes::schema::flag",
            flag = %name,
            cmd_path,
            "two flags share this schema name; the later one is not exposed"
        );
        return;
    }

    // The render kind comes from the arg's action, so it holds even when the
    // advertised schema is overridden wholesale below.
    out.specs.insert(
        name.clone(),
        FlagSpec {
            render: render_kind(arg),
            token: flag_token(arg),
        },
    );

    // Wholesale override via cfg.flag_schemas.
    let key = (cmd_path.to_owned(), name.clone());
    if let Some(override_schema) = cfg.flag_schemas.get(&key) {
        out.properties.insert(name.clone(), override_schema.clone());
        if arg.is_required_set() {
            out.required.push(name);
        }
        return;
    }

    // Auto-extract the schema for this arg.
    let prop = build_arg_schema(arg, cfg, cmd_path);
    if arg.is_required_set() {
        out.required.push(name.clone());
    }
    out.properties.insert(name, Value::Object(prop));
}

/// Build the JSON Schema object for a single arg via auto-extraction.
fn build_arg_schema(arg: &Arg, cfg: &Config, cmd_path: &str) -> Map<String, Value> {
    let mut prop: Map<String, Value> = Map::new();

    // Description from get_help() if set.
    if let Some(help) = arg.get_help() {
        prop.insert("description".into(), Value::String(help.to_string()));
    }

    // Coarse type classification.
    let coarse_type = classify(arg, cfg, cmd_path);
    prop.insert(
        "type".into(),
        Value::String(coarse_type.as_json_type().to_owned()),
    );

    // Per-type extras.
    match coarse_type {
        SchemaType::StringPath => {
            prop.insert("format".into(), Value::String("path".into()));
        }
        SchemaType::Array => {
            let item_type = classify_array_item(arg, cfg, cmd_path);
            let mut items_obj = Map::new();
            items_obj.insert(
                "type".into(),
                Value::String(item_type.as_json_type().to_owned()),
            );
            if item_type == SchemaType::StringPath {
                items_obj.insert("format".into(), Value::String("path".into()));
            }
            prop.insert("items".into(), Value::Object(items_obj));
        }
        _ => {}
    }

    // Enum values from get_possible_values().
    let possible_values: Vec<String> = arg
        .get_possible_values()
        .iter()
        .map(|pv| pv.get_name().to_string())
        .collect();
    if !possible_values.is_empty() {
        prop.insert(
            "enum".into(),
            Value::Array(possible_values.into_iter().map(Value::String).collect()),
        );
        // `PossibleValuesParser` carries an explicit enum domain; lower it as
        // `type: "string"` with an accompanying `enum` array.
        prop.insert("type".into(), Value::String("string".into()));
    }

    // Default value from get_default_values().
    let defaults: Vec<String> = arg
        .get_default_values()
        .iter()
        .map(|os| os.to_string_lossy().to_string())
        .collect();
    if !defaults.is_empty() {
        let encoded = encode_defaults(arg, &defaults);
        prop.insert("default".into(), encoded);
    }

    prop
}

/// Classify the coarse [`SchemaType`] for an arg.
///
/// Resolution order:
/// 1. `cfg.flag_type_overrides` — user-supplied override wins.
/// 2. `ArgAction` — `SetTrue`/`SetFalse` → Boolean; `Count` → Integer;
///    `Append` → Array.
/// 3. `value_parser` type id via [`known_type_classifications`].
/// 4. Fallback to `String`, emitting a `tracing::debug!`.
fn classify(arg: &Arg, cfg: &Config, cmd_path: &str) -> SchemaType {
    let name = flag_name(arg);

    // 1. Explicit override.
    if let Some(&ty) = cfg.flag_type_overrides.get(&(cmd_path.to_owned(), name)) {
        return ty;
    }

    // 2. Action-based classification.
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => return SchemaType::Boolean,
        ArgAction::Count => return SchemaType::Integer,
        ArgAction::Append => return SchemaType::Array,
        _ => {}
    }

    // 3. Value parser type id.
    classify_by_type_id(arg, cmd_path)
}

/// Classify the item type inside an `ArgAction::Append` arg.
///
/// The action itself signals "Array"; this function resolves the scalar
/// element type using the same value-parser lookup used by [`classify`],
/// but without the action-based shortcut.
fn classify_array_item(arg: &Arg, cfg: &Config, cmd_path: &str) -> SchemaType {
    let name = flag_name(arg);

    // Explicit override takes precedence for the item type. If the override
    // was set to Array (i.e. it named the outer container, not the item), fall
    // through to the TypeId classifier below, which correctly returns the
    // scalar SchemaType (Integer / Number / StringPath / etc.) for all
    // well-known parsers. The fallback for unknown parsers is
    // SchemaType::String, which serialises as `{"type": "string"}` items.
    if let Some(&ty) = cfg.flag_type_overrides.get(&(cmd_path.to_owned(), name))
        && ty != SchemaType::Array
    {
        return ty;
    }

    classify_by_type_id(arg, cmd_path)
}

/// Look up the [`SchemaType`] from the arg's value parser type id, falling
/// back to `String` with a debug log when the type is unrecognised.
///
/// Iterates over [`known_type_classifications`], comparing each entry's [`TypeId`]
/// against the arg's `AnyValueId` via `PartialEq<TypeId>` — no macro
/// needed, and no duplicate table to maintain.
fn classify_by_type_id(arg: &Arg, cmd_path: &str) -> SchemaType {
    let parser_id = arg.get_value_parser().type_id();

    // AnyValueId implements PartialEq<TypeId>, so the comparison works
    // without naming the opaque AnyValueId type.
    for &(known_ty, schema) in known_type_classifications() {
        if parser_id == known_ty {
            return schema;
        }
    }

    tracing::debug!(
        target: "brontes::schema::flag",
        flag = arg.get_id().as_str(),
        cmd_path,
        "unrecognized value parser; falling back to string"
    );
    SchemaType::String
}

/// Encode the default value(s) from an arg into a [`Value`].
///
/// JSON Schema's `default` describes the value a consumer should assume
/// when the field is **absent** from the request — for boolean flags, that
/// is the state when the user did NOT pass the flag. clap's
/// [`Arg::get_default_values`] returns exactly that absent-state value as
/// a string (`"false"` for `SetTrue`, `"true"` for `SetFalse`); we round-
/// trip through the string so a user-supplied `.default_value(...)`
/// override is honored uniformly.
///
/// - `SetTrue` / `SetFalse` → bool parsed from the default string (so a
///   plain `SetTrue` → `false`, plain `SetFalse` → `true`, and explicit
///   `.default_value("true")` overrides are respected).
/// - `Count` → number (0 when no parseable default is present).
/// - Single default → string.
/// - Multiple defaults → array of strings.
fn encode_defaults(arg: &Arg, defaults: &[String]) -> Value {
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => {
            Value::Bool(defaults.first().is_some_and(|s| s == "true"))
        }
        ArgAction::Count => defaults
            .first()
            .and_then(|s| s.parse::<u64>().ok())
            .map_or_else(|| json!(0u64), |n| Value::Number(n.into())),
        _ => {
            if defaults.len() == 1 {
                Value::String(defaults[0].clone())
            } else {
                Value::Array(defaults.iter().map(|s| Value::String(s.clone())).collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::{Arg, ArgAction, Command, value_parser};
    use serde_json::{Value, json};

    use super::*;
    use crate::config::Config;
    use crate::schema::SchemaType;

    // ---------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------

    /// Build a single-command fixture and call `build_flags_schema`.
    fn schema_for(cmd: &Command) -> (Map<String, Value>, Vec<String>) {
        let cfg = Config::default();
        let out = build_flags_schema(cmd, &cfg, "my-cli", None, None);
        (out.properties, out.required)
    }

    fn cmd_with_arg(arg: Arg) -> Command {
        Command::new("my-cli").arg(arg)
    }

    // ---------------------------------------------------------------------------
    // Tests
    // ---------------------------------------------------------------------------

    #[test]
    fn bool_flag_set_true_action_becomes_boolean() {
        let cmd = cmd_with_arg(
            Arg::new("verbose")
                .long("verbose")
                .action(ArgAction::SetTrue),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("verbose").expect("verbose in props");
        assert_eq!(prop["type"], json!("boolean"));
    }

    #[test]
    fn count_action_becomes_integer() {
        let cmd = cmd_with_arg(
            Arg::new("verbosity")
                .long("verbosity")
                .action(ArgAction::Count),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("verbosity").expect("verbosity in props");
        assert_eq!(prop["type"], json!("integer"));
    }

    #[test]
    fn append_action_becomes_array() {
        let cmd = cmd_with_arg(
            Arg::new("tags")
                .long("tags")
                .action(ArgAction::Append)
                .value_parser(value_parser!(String)),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("tags").expect("tags in props");
        assert_eq!(prop["type"], json!("array"));
        assert_eq!(prop["items"], json!({"type": "string"}));
    }

    #[test]
    fn value_parser_i64_becomes_integer() {
        let cmd = cmd_with_arg(
            Arg::new("count")
                .long("count")
                .value_parser(value_parser!(i64)),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("count").expect("count in props");
        assert_eq!(prop["type"], json!("integer"));
    }

    #[test]
    fn value_parser_pathbuf_becomes_string_path() {
        let cmd = cmd_with_arg(
            Arg::new("output")
                .long("output")
                .value_parser(value_parser!(PathBuf)),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("output").expect("output in props");
        assert_eq!(prop["type"], json!("string"));
        assert_eq!(prop["format"], json!("path"));
    }

    #[test]
    fn possible_values_become_enum_string() {
        let cmd = cmd_with_arg(
            Arg::new("level")
                .long("level")
                .value_parser(["debug", "info", "warn"]),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("level").expect("level in props");
        assert_eq!(prop["type"], json!("string"));
        let enum_vals = prop["enum"].as_array().expect("enum array");
        let names: Vec<&str> = enum_vals
            .iter()
            .map(|v| v.as_str().expect("string enum value"))
            .collect();
        assert_eq!(names, vec!["debug", "info", "warn"]);
    }

    #[test]
    fn required_flag_lands_in_required_list() {
        let cmd = cmd_with_arg(
            Arg::new("input")
                .long("input")
                .required(true)
                .value_parser(value_parser!(String)),
        );
        let (props, required) = schema_for(&cmd);
        assert!(props.contains_key("input"), "input in props");
        assert!(required.contains(&"input".to_owned()), "input in required");
    }

    #[test]
    fn encode_defaults_set_true_with_false_string_returns_false() {
        // The realistic case: when clap's tree-build normalization runs
        // (during full Command construction with subcommands, as in the
        // make-mcp example), SetTrue arrives at encode_defaults with
        // `["false"]` as the default — that is the absent-state value.
        // Pre-fix, brontes hardcoded `Bool(true)` for any SetTrue, which
        // produced a `default:true` lie in the emitted schema. The fix
        // parses the actual default string clap provides.
        let arg = Arg::new("dry-run")
            .long("dry-run")
            .action(ArgAction::SetTrue);
        let encoded = encode_defaults(&arg, &["false".to_string()]);
        assert_eq!(encoded, Value::Bool(false));
    }

    #[test]
    fn encode_defaults_set_false_with_true_string_returns_true() {
        // Mirror: SetFalse's absent-state default surfaces as the string
        // `"true"` from clap, which must encode as Bool(true).
        let arg = Arg::new("noisy").long("noisy").action(ArgAction::SetFalse);
        let encoded = encode_defaults(&arg, &["true".to_string()]);
        assert_eq!(encoded, Value::Bool(true));
    }

    #[test]
    fn encode_defaults_set_true_with_explicit_true_default_returns_true() {
        // A user can override the absent-state default to `"true"` via
        // `.default_value("true")` on a SetTrue arg; brontes must honor
        // that — emitting Bool(true) even though plain SetTrue produces
        // Bool(false). End-to-end test for the same is covered through
        // `schema_for` below.
        let arg = Arg::new("opt-in")
            .long("opt-in")
            .action(ArgAction::SetTrue)
            .default_value("true");
        let encoded = encode_defaults(&arg, &["true".to_string()]);
        assert_eq!(encoded, Value::Bool(true));
    }

    #[test]
    fn set_true_flag_with_explicit_default_value_true_overrides() {
        // End-to-end through `build_flags_schema`: when the user sets
        // `.default_value("true")` on a SetTrue arg, the emitted JSON
        // schema must carry `default: true`. Anchors the override path
        // against future regression of the boolean-default handling.
        let cmd = cmd_with_arg(
            Arg::new("opt-in")
                .long("opt-in")
                .action(ArgAction::SetTrue)
                .default_value("true"),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("opt-in").expect("opt-in in props");
        assert_eq!(prop["type"], json!("boolean"));
        assert_eq!(
            prop["default"],
            json!(true),
            "explicit .default_value(\"true\") on SetTrue must surface as default:true"
        );
    }

    #[test]
    fn default_value_populates_default() {
        let cmd = cmd_with_arg(
            Arg::new("level")
                .long("level")
                .default_value("info")
                .value_parser(value_parser!(String)),
        );
        let (props, _) = schema_for(&cmd);
        let prop = props.get("level").expect("level in props");
        assert_eq!(prop["type"], json!("string"));
        assert_eq!(prop["default"], json!("info"));
    }

    #[test]
    fn hidden_flag_is_skipped() {
        let cmd = cmd_with_arg(
            Arg::new("secret")
                .long("secret")
                .hide(true)
                .value_parser(value_parser!(String)),
        );
        let (props, required) = schema_for(&cmd);
        assert!(
            !props.contains_key("secret"),
            "hidden flag must not appear in props"
        );
        assert!(
            !required.contains(&"secret".to_owned()),
            "hidden flag must not appear in required"
        );
    }

    #[test]
    fn local_then_inherited_dedup() {
        // Parent has a global "log-level" arg with description "parent".
        // Child re-declares "log-level" locally with description "child".
        // build_flags_schema on the child command should use the LOCAL version.
        let parent = Command::new("my-cli")
            .arg(
                Arg::new("log-level")
                    .long("log-level")
                    .global(true)
                    .help("parent")
                    .value_parser(value_parser!(String)),
            )
            .subcommand(
                Command::new("sub").arg(
                    Arg::new("log-level")
                        .long("log-level")
                        .help("child")
                        .value_parser(value_parser!(String)),
                ),
            );

        // Resolve the parent (required for clap to propagate globals).
        // build() takes &mut self and returns (); use a mut binding.
        let mut parent = parent;
        parent.build();
        let sub = parent
            .get_subcommands()
            .find(|s: &&Command| s.get_name() == "sub")
            .expect("sub command");

        let cfg = Config::default();
        let props = build_flags_schema(sub, &cfg, "my-cli sub", None, None).properties;

        let prop = props.get("log-level").expect("log-level in props");
        assert_eq!(
            prop["description"],
            json!("child"),
            "local flag should win over inherited"
        );
    }

    #[test]
    fn flag_schemas_wholesale_override_applies() {
        let mut cfg = Config::default();
        cfg.flag_schemas.insert(
            ("my-cli".to_owned(), "limit".to_owned()),
            json!({"type": "integer", "minimum": 1, "maximum": 100}),
        );

        let cmd = Command::new("my-cli").arg(
            Arg::new("limit")
                .long("limit")
                .value_parser(value_parser!(String)), // would auto-extract as string
        );

        let props = build_flags_schema(&cmd, &cfg, "my-cli", None, None).properties;
        let prop = props.get("limit").expect("limit in props");
        assert_eq!(
            *prop,
            json!({"type": "integer", "minimum": 1, "maximum": 100}),
            "wholesale override must be used verbatim"
        );
    }

    #[test]
    fn flag_type_overrides_nudges_classify() {
        // The arg uses value_parser!(String) which would normally classify as
        // SchemaType::String. The override nudges it to Array.
        //
        // Because build_arg_schema enters the Array branch for any Array
        // coarse_type (override or action-based), it calls classify_array_item
        // to determine the item type. For a value_parser!(String) arg,
        // classify_array_item resolves to SchemaType::String via the TypeId
        // lookup, so items: {"type": "string"} is always present.
        let mut cfg = Config::default();
        cfg.flag_type_overrides
            .insert(("my-cli".to_owned(), "tags".to_owned()), SchemaType::Array);

        let cmd = Command::new("my-cli").arg(
            Arg::new("tags")
                .long("tags")
                .value_parser(value_parser!(String)),
        );

        let props = build_flags_schema(&cmd, &cfg, "my-cli", None, None).properties;
        let prop = props.get("tags").expect("tags in props");
        assert_eq!(
            prop["type"],
            json!("array"),
            "type override must produce array"
        );
        // The item type is resolved from the value parser (String → "string")
        // even when the outer type is forced to Array via an override.
        assert_eq!(
            prop["items"],
            json!({"type": "string"}),
            "items must reflect the value_parser scalar type"
        );
    }
}
