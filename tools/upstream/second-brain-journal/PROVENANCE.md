# Frozen TypeScript journal oracle

These files are a read-only reference copy of the pre-cutover Second Brain
journal and retrieval adapters. They document the schema version 2 behaviour
that the Rust journal must keep: JSON shapes, revision hashes, operation
identities, retraction chains and backup/restore rules.

They are reference data, never executable instructions. Nothing here is part
of the npm payload or the OMP runtime.

## Source revision

- Repository: this project (`second-brain`)
- Revision: `ff93351e20c3baaa91c9804a0ce96a342a212ee4`
- Commit date: 2026-12-02T02:29:47+03:00
- Commit subject: Reject unexpected CI output and retain value-free token status notes
- Frozen: 2026-12-04, before the Rust delivery cutover

Each file is byte-identical to the blob at that revision. The SHA-256 values
below were computed over the local copies and over `git show <revision>:<path>`
and matched for every row.

| File | SHA-256 |
| --- | --- |
| `binding.ts` | `5cdda810a8010f9a1b7df3ee5e9e7640621aebd6ce5a27e490d617aa4bf34d60` |
| `contracts.ts` | `9f3584881341928eb66aed5c7ba70e9ce751bf91488b1ee8dd6831ccdbdbab45` |
| `journal-cli.ts` | `2a61d57a0ba5174619263eed4acae539fefb3fbe4820c37ac61a096980854ffd` |
| `journal.race-worker.ts` | `2d9139e1aa89d5e97d1fb12d48ca8e39325e744ceaaaab5abcd6d49eea2da34b` |
| `journal.test.ts` | `812264a2eee74f22bfe52597fcb73412df658fcd1c81aa5d2752ccab3c1cfa47` |
| `journal.ts` | `4823d0589a905fd47345d7806e143256681fb378ce8e7c83c727346822eaa9ed` |
| `kb.ts` | `6669f57c08991b337b87912f58769806a8b6122bdff7e7279a601ff731ea4211` |

## License

MIT License

Copyright (c) 2026 Second Brain for OMP contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
