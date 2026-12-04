use wefti_json::Value;

use crate::{analysis, json::object, position::PositionEncoding};

/// The method that formats a document.
pub(super) const FORMATTING_METHOD: &str = "textDocument/formatting";

/// Build the `initialize` result.
///
/// Set `register_formatting` if the server registers formatting later with its own
/// document selector. The result then has no static formatting capability.
pub(super) fn capabilities(encoding: PositionEncoding, register_formatting: bool) -> Value {
    object([
        (
            "serverInfo",
            object([
                ("name", Value::string("wefti-lsp")),
                ("version", Value::string(env!("CARGO_PKG_VERSION"))),
            ]),
        ),
        (
            "capabilities",
            object([
                ("positionEncoding", Value::string(encoding.name())),
                (
                    "textDocumentSync",
                    object([
                        ("openClose", Value::Bool(true)),
                        ("change", Value::Int(2)),
                        ("save", object([("includeText", Value::Bool(true))])),
                    ]),
                ),
                ("documentSymbolProvider", Value::Bool(true)),
                (
                    "documentFormattingProvider",
                    Value::Bool(!register_formatting),
                ),
                ("definitionProvider", Value::Bool(true)),
                ("referencesProvider", Value::Bool(true)),
                (
                    "renameProvider",
                    object([("prepareProvider", Value::Bool(true))]),
                ),
                ("hoverProvider", Value::Bool(true)),
                ("codeActionProvider", Value::Bool(true)),
                (
                    "inlayHintProvider",
                    object([("resolveProvider", Value::Bool(false))]),
                ),
                (
                    "codeLensProvider",
                    object([("resolveProvider", Value::Bool(false))]),
                ),
                (
                    "executeCommandProvider",
                    object([(
                        "commands",
                        Value::Array(vec![Value::string("wefti.openPackage")]),
                    )]),
                ),
                (
                    "completionProvider",
                    object([(
                        "triggerCharacters",
                        Value::Array(["$", "{", "<", ":"].map(Value::string).into()),
                    )]),
                ),
                (
                    "semanticTokensProvider",
                    object([
                        ("full", Value::Bool(true)),
                        (
                            "legend",
                            object([
                                (
                                    "tokenTypes",
                                    Value::Array(analysis::TOKEN_TYPES.map(Value::string).into()),
                                ),
                                (
                                    "tokenModifiers",
                                    Value::Array(
                                        analysis::TOKEN_MODIFIERS.map(Value::string).into(),
                                    ),
                                ),
                            ]),
                        ),
                    ]),
                ),
            ]),
        ),
    ])
}
