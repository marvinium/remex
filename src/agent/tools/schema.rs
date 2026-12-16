use std::sync::LazyLock;

use serde_json::{json, Value};

pub(crate) static READ: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": {"type": "string"},
            "offset": {
                "type": "integer",
                "minimum": 0,
                "description": "First line, from 1."
            },
            "limit": {
                "type": "integer",
                "minimum": 0,
                "description": "Line count."
            }
        },
        "required": ["path"]
    })
});

pub(crate) static WRITE: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": {"type": "string"},
            "content": {"type": "string"}
        },
        "required": ["path", "content"]
    })
});

pub(crate) static EDIT: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": {"type": "string"},
            "edits": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "old_text": {"type": "string"},
                        "new_text": {"type": "string"},
                        "replace_all": {
                            "description": "Replace every match, not exactly one.",
                            "type": "boolean"
                        }
                    },
                    "additionalProperties": false,
                    "required": ["old_text", "new_text"]
                },
                "minItems": 1
            }
        },
        "required": ["path", "edits"]
    })
});

pub(crate) static GLOB: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": {"type": "string"},
            "depth": {
                "type": "integer",
                "minimum": 0,
                "description": "Levels to list; 1 is the directory's own entries."
            },
            "pattern": {
                "type": "string",
                "description": "Glob such as `**/*.rs`."
            },
            "hidden": {
                "type": "boolean",
                "description": "Include hidden paths such as `.github/`."
            }
        }
    })
});

pub(crate) static GREP: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Regex; with `files`, empty lists every file."
            },
            "path": {
                "type": "string",
                "description": "Directory or file."
            },
            "glob": {
                "type": "string",
                "description": "Glob such as `*.rs`."
            },
            "hidden": {
                "type": "boolean",
                "description": "Include hidden paths such as `.github/`."
            },
            "files": {
                "type": "boolean",
                "description": "Only the paths of files with a match."
            }
        },
        "required": ["pattern"]
    })
});

pub(crate) static SHELL: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "command": {"type": "string"},
            "timeout_secs": {
                "type": "integer",
                "minimum": 0,
                "description": "Seconds before it is stopped."
            },
            "cwd": {
                "type": "string",
                "description": "Relative to the working directory."
            }
        },
        "required": ["command"]
    })
});
