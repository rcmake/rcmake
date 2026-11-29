; SPDX-License-Identifier: MIT OR Apache-2.0

("(" @open
  ")" @close)

("{" @open
  "}" @close)

("\"" @open
  "\"" @close)

(bracket_argument
  (bracket_argument_open) @open
  (bracket_argument_close) @close)
