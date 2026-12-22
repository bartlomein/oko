# Test fixtures

Source files the unit tests read as input. Nothing here is compiled into `oko`.

| Folder | What it is | Licence |
| --- | --- | --- |
| `click/` | `core.py` from [Click](https://github.com/pallets/click), unmodified | BSD-3-Clause |
| `httpx/` | `_auth.py` and `test_auth.py` from [HTTPX](https://github.com/encode/httpx), unmodified | BSD-3-Clause |
| `chi/` | `throttle.go` and `realip.go` from [chi](https://github.com/go-chi/chi), unmodified | MIT |
| `address/`, `cleanup/`, `converter/` | Written for these tests | MIT, as the rest of this repository |

The licence texts for the borrowed files are in `THIRD_PARTY_NOTICES.md`.
Several tests address these files by line number, so do not reformat them.
