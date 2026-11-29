; SPDX-License-Identifier: MIT OR Apache-2.0

(function_command
  (function) @context
  (argument_list
    .
    (argument) @name)) @item

(macro_command
  (macro) @context
  (argument_list
    .
    (argument) @name)) @item

((normal_command
  (identifier) @context
  (argument_list
    .
    (argument) @name)) @item
  (#match? @context "^(?i:project|add_executable|add_library|add_custom_target|option)$"))

; `add_test(NAME <name> ...)`
((normal_command
  (identifier) @context
  (argument_list
    .
    (argument) @_keyword
    .
    (argument) @name)) @item
  (#match? @context "^(?i:add_test)$")
  (#eq? @_keyword "NAME"))
