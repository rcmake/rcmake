; SPDX-License-Identifier: MIT OR Apache-2.0
; A later pattern wins over an earlier one.

[
  (line_comment)
  (bracket_comment)
] @comment

[
  (quoted_argument)
  (bracket_argument)
] @string

(escape_sequence) @string.escape

(normal_command
  (identifier) @function)

((normal_command
  (identifier) @keyword)
  (#match? @keyword "^(?i:return|break|continue)$"))

[
  (if)
  (elseif)
  (else)
  (endif)
  (foreach)
  (endforeach)
  (while)
  (endwhile)
  (function)
  (endfunction)
  (macro)
  (endmacro)
  (block)
  (endblock)
] @keyword

(function_command
  (argument_list
    .
    (argument) @function))

(macro_command
  (argument_list
    .
    (argument) @function))

((argument
  (unquoted_argument) @constant)
  (#match? @constant "^(PUBLIC|PRIVATE|INTERFACE|IMPORTED|ALIAS|CACHE|FORCE|PARENT_SCOPE|GLOBAL|STATIC|SHARED|OBJECT|MODULE|REQUIRED|QUIET|CONFIG|COMPONENTS|OPTIONAL_COMPONENTS|VERSION|LANGUAGES|TARGETS|FILES|DESTINATION|NAMESPACE|EXPORT|FILE_SET|BASE_DIRS|SYSTEM|COMMAND|DEPENDS|OUTPUT|PROPERTIES|PROPERTY|NAME|APPEND|STATUS|WARNING|FATAL_ERROR)$"))

((argument
  (unquoted_argument) @boolean)
  (#match? @boolean "^((?i:ON|OFF|TRUE|FALSE|YES|NO|IGNORE|NOTFOUND)|.+-NOTFOUND)$"))

((argument
  (unquoted_argument) @number)
  (#match? @number "^[0-9]+(\\.[0-9]+)*(\\.\\.\\.[0-9]+(\\.[0-9]+)*)?$"))

((argument
  (unquoted_argument) @string.special)
  (#match? @string.special "\\$<"))

(if_command
  (argument_list
    (argument
      (unquoted_argument) @operator))
  (#match? @operator "^(AND|OR|NOT|COMMAND|POLICY|TARGET|TEST|DEFINED|EXISTS|IN_LIST|MATCHES|STREQUAL|STRLESS|STRGREATER|STRLESS_EQUAL|STRGREATER_EQUAL|EQUAL|LESS|GREATER|LESS_EQUAL|GREATER_EQUAL|VERSION_EQUAL|VERSION_LESS|VERSION_GREATER|VERSION_LESS_EQUAL|VERSION_GREATER_EQUAL|PATH_EQUAL|IS_ABSOLUTE|IS_DIRECTORY|IS_EXECUTABLE|IS_NEWER_THAN|IS_READABLE|IS_SYMLINK|IS_WRITABLE)$"))

(elseif_command
  (argument_list
    (argument
      (unquoted_argument) @operator))
  (#match? @operator "^(AND|OR|NOT|COMMAND|POLICY|TARGET|TEST|DEFINED|EXISTS|IN_LIST|MATCHES|STREQUAL|STRLESS|STRGREATER|STRLESS_EQUAL|STRGREATER_EQUAL|EQUAL|LESS|GREATER|LESS_EQUAL|GREATER_EQUAL|VERSION_EQUAL|VERSION_LESS|VERSION_GREATER|VERSION_LESS_EQUAL|VERSION_GREATER_EQUAL|PATH_EQUAL|IS_ABSOLUTE|IS_DIRECTORY|IS_EXECUTABLE|IS_NEWER_THAN|IS_READABLE|IS_SYMLINK|IS_WRITABLE)$"))

(while_command
  (argument_list
    (argument
      (unquoted_argument) @operator))
  (#match? @operator "^(AND|OR|NOT|COMMAND|POLICY|TARGET|TEST|DEFINED|EXISTS|IN_LIST|MATCHES|STREQUAL|STRLESS|STRGREATER|STRLESS_EQUAL|STRGREATER_EQUAL|EQUAL|LESS|GREATER|LESS_EQUAL|GREATER_EQUAL|VERSION_EQUAL|VERSION_LESS|VERSION_GREATER|VERSION_LESS_EQUAL|VERSION_GREATER_EQUAL|PATH_EQUAL|IS_ABSOLUTE|IS_DIRECTORY|IS_EXECUTABLE|IS_NEWER_THAN|IS_READABLE|IS_SYMLINK|IS_WRITABLE)$"))

(variable) @variable

[
  "ENV"
  "CACHE"
] @keyword

[
  "$"
  "{"
  "}"
] @punctuation.special

[
  "("
  ")"
] @punctuation.bracket
