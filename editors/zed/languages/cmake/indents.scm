; SPDX-License-Identifier: MIT OR Apache-2.0
; `elseif` and `else` outdent through `decrease_indent_pattern` in config.toml.

(if_condition
  (endif_command) @end) @indent

(foreach_loop
  (endforeach_command) @end) @indent

(while_loop
  (endwhile_command) @end) @indent

(function_def
  (endfunction_command) @end) @indent

(macro_def
  (endmacro_command) @end) @indent

(block_def
  (endblock_command) @end) @indent

(_
  "("
  ")" @end) @indent
