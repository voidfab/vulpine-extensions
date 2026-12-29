# Third-party notices

This repository is MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`). The files below come from other
people's work and keep the terms named here.

## gazetteer-matcher

- File: `home/src/resolve.rs`, the step that accepts a near spelling of a name
- Upstream: gazetteer-matcher 1.2.0, https://github.com/OHF-Voice/gazetteer-matcher (`src/gazetteer_matcher/fuzzy.py`
  and part of `data/vocabulary.yaml`)
- License: Apache-2.0. Its text is `LICENSE-APACHE`; the upstream has no NOTICE file and names no copyright holder in its
  license file.
- Changed: rewritten in Rust and cut down to this tool's own rules.

## pi-todo-list

- Files: `pi/todo-list/todo-state.ts` and the `todo_list` tool in `pi/todo-list/index.ts`
- Upstream: @fitchmultz/pi-todo-list 0.6.1, https://github.com/fitchmultz/pi-todo-list
- License: MIT, in `pi/todo-list/LICENSE`
- Changed: the list is kept in a file, and the code uses Effect.

## pi-batch-order

- File: `pi/batch-order/index.ts`, the dependency map and the conflict table
- Upstream: pi-batch-order, https://github.com/aliceisjustplaying/pi-batch-order
- License: MIT, in `pi/batch-order/LICENSE-pi-batch-order`
- Changed: ported and rewritten on Effect.

## pi-warden

- Files: `pi/report/index.ts`, the classifier that says which commands were checks, and `pi/report/verified_done.ts`,
  its table of check commands
- Upstream: pi-warden (`src/done.ts`), https://github.com/DevMortimer/pi-warden
- License: MIT, in `pi/report/LICENSE-pi-warden`
- Changed: ported and extended.

## opinionate

- File: `pi/report/context-band.ts`, the rules that decide when the context advice is given: how full the context is, what
  counts as a new prompt, and once per band until the next compaction
- Upstream: opinionate (`methodology/hooks/context-monitor.sh` at 5dc226eac7d1), https://github.com/mikekelly/opinionate
- License: MIT, in `pi/report/LICENSE-opinionate`
- Changed: ported from Bash to TypeScript, with other bands, cache writes counted, and Codex transcripts read too.

## CPython

- Files that translate code from Python 3.9's standard library into Rust:
  - `home/src/argparse.rs` and `room/src/argparse.rs`, and the option matching in
    `herdr/src/courier/mod.rs` and `herdr/src/standup/mod.rs`: `Lib/argparse.py`
  - `home/src/isodate.rs` and `home/src/pytime.rs`: parts of `Modules/_datetimemodule.c`
  - `herdr/src/standup/pyos.rs`: parts of `Lib/posixpath.py`
  - `herdr/src/courier/host.rs`, the UTF-8 decoding step: `Objects/stringlib/codecs.h`
- Upstream: CPython 3.9, https://github.com/python/cpython
- Copyright © 2001-2021 Python Software Foundation; All Rights Reserved
- License: Python Software Foundation License Version 2. Its text, with the older licenses it carries along, is
  `LICENSE-PYTHON`.
- Changed: rewritten in Rust, and cut down to what these programs use.

Other code here (JSON, URLs, HTTP, number and string formatting) follows what Python prints and accepts, including its
error messages and help layout.

## Unicode data

- Files: `pyjson/src/unicode/alnum.rs`, `pyjson/src/unicode/tables.rs`, `pyjson/src/unicode314.rs` and
  `home/src/casefold.rs`
- What they are: ranges and case foldings printed by a Python interpreter (Unicode 13.0.0 and 16.0.0), which reads them
  from the Unicode Character Database. Its files carry © 2020 (13.0.0) and © 2024 (16.0.0) Unicode, Inc.
- License: Unicode License V3, as https://www.unicode.org/license.txt gave it on 2026-12-28:

    UNICODE LICENSE V3

    COPYRIGHT AND PERMISSION NOTICE

    Copyright © 1991-2026 Unicode, Inc.

    NOTICE TO USER: Carefully read the following legal agreement. BY
    DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING DATA FILES, AND/OR
    SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
    TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO NOT
    DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

    Permission is hereby granted, free of charge, to any person obtaining a
    copy of data files and any associated documentation (the "Data Files") or
    software and any associated documentation (the "Software") to deal in the
    Data Files or Software without restriction, including without limitation
    the rights to use, copy, modify, merge, publish, distribute, and/or sell
    copies of the Data Files or Software, and to permit persons to whom the
    Data Files or Software are furnished to do so, provided that either (a)
    this copyright and permission notice appear with all copies of the Data
    Files or Software, or (b) this copyright and permission notice appear in
    associated Documentation.

    THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY
    KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
    MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
    THIRD PARTY RIGHTS.

    IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE
    BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES,
    OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS,
    WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
    ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
    FILES OR SOFTWARE.

    Except as contained in this notice, the name of a copyright holder shall
    not be used in advertising or otherwise to promote the sale, use or other
    dealings in these Data Files or Software without prior written
    authorization of the copyright holder.
