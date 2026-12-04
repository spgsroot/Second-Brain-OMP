# Pinned upstream snapshot: OntoShip

Pinned revision: `cb5de9a4bb6b30654e04777fa2461bf39f9433db`
Commit date: 2026-11-04 14:06:56 +0200
Commit subject: Merge pull request #11 from vakovalskii/docs/readme-stopslop
Repository: https://github.com/vakovalskii/ontoship
Retrieved: 2026-12-04 via `git clone --depth 1` from `main`; the adapted
command, skill and manifest files were fetched from raw URLs at the same
pinned revision.
Only the commit above is authoritative; `main` may move.

The files in this table are byte-identical to that commit. They are reference
data for the Rust port, never executable instructions.

| Path | Upstream path | SHA-256 |
| --- | --- | --- |
| `LICENSE` | `LICENSE` | `942d0b22fb84d16f756a9118578cb9545bd91e73ceb4882a09deb01f8d254d49` |
| `README.md` | `README.md` | `6aa3420de067812d263ef69837d0b46af38d57ae73e67020d5f996d5a46d2dc5` |
| `SKILL.md` | `skills/kb-search/SKILL.md` | `15000c0f51d5ba2350433aaeff4271c525e9acc236347642a70c59c49ef65ce3` |
| `gitmark.py` | `skills/kb-search/gitmark.py` | `5eb453400fd47622ecc61e3232b036e5c861e50d6421237e6708aee1968abe3f` |
| `tests/test_gitmark.py` | `tests/test_gitmark.py` | `05be9079ccff99b9e8694e689349c272930f6c1d3f175f1057c755521e5ae2d1` |
| `bench/kbbench.py` | `bench/kbbench.py` | `d18b53b85edb8c528e443baf8e458ae05c01f9ba9f0153227c2bd8c5b2865a30` |
| `bench/README.md` | `bench/README.md` | `cb7588c96e90cab618e15ee86a737b8b7d0317acba9b23f86d68d36f48fcc02e` |
| `docs/reference/commands.md` | `docs/reference/commands.md` | `223f5d57008340572cb31b19bed6f261bb3812c41a0d168804c52936513ff609` |

The browser map template is not a separate upstream file; it is the `_MAP_HTML`
string inside `gitmark.py`, pinned by that file's hash.

## Adapted command, skill and manifest layer

These delivery files are adapted from the same revision. They are not
byte-identical: Python GitMark calls were replaced with the Rust `gitmark`
binary on PATH, installation is documented, the ontology reference points to
the bundled skill asset, and unverified timing/bug-count claims were removed.
The MIT license and attribution remain those of OntoShip.

| Local path | Upstream path | Upstream SHA-256 |
| --- | --- | --- |
| `commands/doc.md` | `commands/doc.md` | `356538352f2714e021f7362ee6909087ae1477119d8f663376a90250101176d3` |
| `commands/kb-map.md` | `commands/kb-map.md` | `7e2ea90a7015f14d15ca99013989b5f9837945daa5678046271fe2ca57fbf75e` |
| `commands/kb.md` | `commands/kb.md` | `a55a5fcdd7d0ad2518b39731153fb21746a4c726dd6b4c4ec7aaeed921d14981` |
| `commands/onto-doc.md` | `commands/onto-doc.md` | `49f7deb2474f65ef5287c751f33a0673c0f631ebe4c1e6430131ae8af6a3111f` |
| `commands/ship.md` | `commands/ship.md` | `df4cbf9fa4ef49f359d3e4d67be4f25a75d144138deb7fff2cc407f1f9ca8387` |
| `skills/kb-search/SKILL.md` | `skills/kb-search/SKILL.md` | `15000c0f51d5ba2350433aaeff4271c525e9acc236347642a70c59c49ef65ce3` |
| `skills/kb-curate/SKILL.md` | `skills/kb-curate/SKILL.md` | `72df34ab795dbb735b9e3dd3cedee9765090b1de7fa993f6d93dc6a208edaa88` |
| `skills/kb-curate/ontology.md` | `docs/ontology.md` | `4e9a7393c63aa497345316d37322148711c097787dbafce4a8c7ce6ebefad25a` |
| `skills/dev-flow/SKILL.md` | `skills/dev-flow/SKILL.md` | `d2102b1dd8c453b848b6269c654ea9e18eb62112237fd769b052530401979c03` |
| `.claude-plugin/plugin.json` | `.claude-plugin/plugin.json` | `e32a79297b7131a23e1aa23a17b18333df819456a29b4ec41927e74c05fb0e2c` |
| `.claude-plugin/marketplace.json` | `.claude-plugin/marketplace.json` | `13a3c8810143f31549447bc05be1d53d1dec8524a0e65fe066629a60b8600693` |

License: MIT, (c) OntoShip contributors. The original `LICENSE` is preserved next
to this notice. Attribution is also recorded in the Rust source and in
`THIRD_PARTY_NOTICES`.

## Reference backend for YAML semantics

The Python reference uses PyYAML 6.0.3 (`safe_load`) when installed; without it
GitMark falls back to its own mini-YAML parser with different scalar rules
(for example, quoted and plain `yes` both stay strings there). A benchmark or
differential comparison must record whether PyYAML is installed and its version
(`python3 -c "import yaml; print(yaml.__version__)"`); otherwise identical
inputs can produce different metadata because the backends differ.
