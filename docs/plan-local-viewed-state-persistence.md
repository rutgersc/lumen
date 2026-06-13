# Plan: local "viewed/seen" state persistence for lumen

[[lumen-pr-github-only]] [[lumen-install-locked]]

Persist per-diff **viewed/seen** state (files + hunks) to a local store so it survives across lumen
sessions for plain `lumen diff <ref>` — making review state durable for forges that don't expose it
server-side (GitLab, Bitbucket), without touching the GitHub `--pr` path.

> **Context**
> - repo: `lumen` (jnsahaj/lumen), local clone `F:\GitRepos\lumen`
> - branch/commit: `main` @ `fcccb8c` (v2.30.0)
> - claude session: `85d3d958-a385-4c48-b2b6-71c3434edaf3` (2026-06-13) — design only, not yet implemented
> - motivation: GitLab MR "Viewed" is browser `localStorage`, not server-side (gitlab-org/gitlab#322798, #466297); Bitbucket likewise. So lumen-local persistence is the *only* durable seen-state for non-GitHub reviews.

---

## 1. Current behavior (verified this session)

Three separate mechanisms exist today; none persist to disk for a local commit:

| Path | Store | Persistence |
|---|---|---|
| GitHub PR (`--pr`) | GitHub server via GraphQL `markFileAsViewed` (`mod.rs:262`), synced on open (`app.rs:285`) | survives restarts (server-side) |
| `--stacked` | `stacked_viewed_files: HashMap<commit_id, HashSet<filename>>` (`state.rs:174`, save/load `:693`/`:709`) | in-memory only, lost on quit |
| plain `lumen diff <ref>` | `viewed_files: HashSet<usize>` + `viewed_hunks: HashMap<filename, HashSet<usize>>` (`state.rs:154-157`, init empty `:288`) | **none** — gone on quit |

Toggle sites (where state mutates today):
- file viewed toggle — `app.rs:~1653` (currently only fires `mark_file_as_viewed_async` when `pr_info.is_some()`)
- hunk viewed toggle (`m`) — `app.rs:~1725` (`state.viewed_hunks.entry(filename).or_default()`)

## 2. Goal & non-goals

**Goal**
- Durable, forge-agnostic seen-state for `lumen diff <commit>` and `<a>..<b>` / `<a>...<b>` ranges.
- File-level **and** hunk-level (the codebase already tracks both).
- Zero change to the GitHub `--pr` behavior (it already persists server-side; local store would be redundant there → skip when `pr_info.is_some()`).

**Non-goals**
- No GitLab/Bitbucket API integration (separate, larger effort; and GitLab has no server-side store to sync with anyway).
- No persistence for working-tree diffs (`WorkingTree`, `RangeToWorkingTree`) — content is mutable, so there's no stable key. Explicitly skipped.

## 3. The fact being persisted (event framing)

### 3.1 Events — the durable facts (schema)

The durable facts are the toggles, tagged by what they're about:

```
FileMarkedViewed   { *repo, *diffKey, *path, at }
FileUnmarked       { *repo, *diffKey, *path, at }
HunkMarkedViewed   { *repo, *diffKey, *path, *hunkIndex, at }
HunkUnmarked       { *repo, *diffKey, *path, *hunkIndex, at }
```

`repo` is implicit in storage (the `<common-git-dir>/lumen/viewed.json` lives in the repo's shared common
git-dir, so it's **one store shared by all worktrees** — see §4.1); it's an identity here because the fold
is *about* a `(repo, diffKey, path[, hunk])`. `diffKey` must be stable for the fold to mean anything —
hence working-tree diffs are excluded.

### 3.2 Concrete events — reviewing BlackLotus `1d8efc41` over two sittings

Reviewer runs `lumen diff 1d8efc41e820` — from the canonical clone `F:/Source/BlackLotus` **or any of its
worktrees** (e.g. `…/ELAB-20244/BlackLotus-ELAB-20244`); all resolve to the same common repo, so the events
below land in one shared store. `diffKey` resolves to the full SHA (`Single(sha)`); `repo` is that common
repo. Timeline (ordered):

```
# Sitting 1 — 2026-06-13 afternoon
FileMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.ApplicationCore/Deciders/Decider.cs",                 at: 2026-06-13T17:50:04Z }
HunkMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.SourceGenerators/DecisionModelSourceGenerator.cs",   *hunkIndex: 0, at: 2026-06-13T17:51:18Z }
HunkMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.SourceGenerators/DecisionModelSourceGenerator.cs",   *hunkIndex: 1, at: 2026-06-13T17:51:40Z }
FileMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.ApplicationCore/Deciders/DeciderDcbEventExtensions.cs", at: 2026-06-13T17:52:10Z }
FileUnmarked     { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.ApplicationCore/Deciders/Decider.cs",                 at: 2026-06-13T17:55:30Z }   # spotted an issue, re-opening

# Sitting 2 — 2026-06-14 morning (fresh lumen process; state loaded from disk)
FileMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "lib/BlackLotus.ApplicationCore/Deciders/Decider.cs",                 at: 2026-06-14T09:12:00Z }
FileMarkedViewed { *repo: "F:/Source/BlackLotus", *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30", *path: "reference-architecture/src/ReferenceArchitecture.ApplicationCore/Seating/Projections/NextTicketNumberProjection.cs", at: 2026-06-14T09:13:27Z }
```

### 3.3 Read model — `ViewedState` (the fold)

**Schema** — the projection folded per `(repo, diffKey)`; `files` and `hunks` are independent dimensions
(matching lumen's separate `viewed_files` / `viewed_hunks`):

```
ViewedState {
  *repo,
  *diffKey,
  files:  Set<path>,                 # whole-file marks
  hunks:  Map<path, Set<hunkIndex>>, # partial (per-hunk) marks
}
```

**Fold rules** (apply in `at` order; set membership, not counts):
- `FileMarkedViewed` → `files += path`     `FileUnmarked` → `files -= path`
- `HunkMarkedViewed` → `hunks[path] += i`   `HunkUnmarked` → `hunks[path] -= i`

**Folded example** — applying §3.2's timeline yields one `ViewedState`:

```
ViewedState {
  *repo:    "F:/Source/BlackLotus",
  *diffKey: "1d8efc41e820b6f6f7432d82ba6656eec70abc30",
  files: {
    "lib/BlackLotus.ApplicationCore/Deciders/Decider.cs",                  # unmarked 17:55, re-marked next morning → net viewed
    "lib/BlackLotus.ApplicationCore/Deciders/DeciderDcbEventExtensions.cs",
    "reference-architecture/src/ReferenceArchitecture.ApplicationCore/Seating/Projections/NextTicketNumberProjection.cs",
  },
  hunks: {
    "lib/BlackLotus.SourceGenerators/DecisionModelSourceGenerator.cs": { 0, 1 },  # partial — not in files (whole file not marked)
  },
}
```

**Persisted form** (`<git-dir>/lumen/viewed.json`) — one entry per `diffKey`, filename-keyed:

```json
{
  "version": 1,
  "entries": {
    "1d8efc41e820b6f6f7432d82ba6656eec70abc30": {
      "files": [
        "lib/BlackLotus.ApplicationCore/Deciders/Decider.cs",
        "lib/BlackLotus.ApplicationCore/Deciders/DeciderDcbEventExtensions.cs",
        "reference-architecture/src/ReferenceArchitecture.ApplicationCore/Seating/Projections/NextTicketNumberProjection.cs"
      ],
      "hunks": {
        "lib/BlackLotus.SourceGenerators/DecisionModelSourceGenerator.cs": [0, 1]
      }
    }
  }
}
```

**In-memory form** after load (the runtime `AppState`, with the filename↔index bridge §4.3 — given this
commit's file order `0:Decider.cs, 1:DeciderDcbEventExtensions.cs, 2:DecisionModelSourceGenerator.cs, …, 4:NextTicketNumberProjection.cs`):

```
viewed_files: HashSet<usize>            = { 0, 1, 4 }
viewed_hunks: HashMap<String, Set<usize>> = { "lib/BlackLotus.SourceGenerators/DecisionModelSourceGenerator.cs": {0, 1} }
```

These are lumen's **actual** runtime fields (`state.rs:154`/`157`), unchanged by this feature. Note the
keying asymmetry the persistence layer must respect:
- `viewed_hunks` is **already filename-keyed** in memory — its doc-comment says *"keyed by filename (stable
  across reloads)"* — so it maps **1:1** to the on-disk `hunks`, no transform.
- `viewed_files` is **index-keyed** (`HashSet<usize>`, indices into the file list), so *only it* needs the
  filename↔index bridge (§4.3) on load/save; indices shift with `-f` and add/delete, filenames don't.

The unmark-then-remark on `Decider.cs` is exactly why the fold is a set, not an append count.

## 4. Design

### 4.1 Storage location — `<common-git-dir>/lumen/viewed.json` (shared across worktrees)
- **Requirement**: seen-state must be shared across all worktrees of a repo (eLab/BlackLotus per-ticket worktrees).
- Lives inside the repo's **shared common git-dir**, so it's naturally untracked (no `.gitignore`) and one store serves every worktree + the main checkout.
- Resolve via libgit2 **`repository.commondir()`**, NOT `path()`:
  - `path()` for a linked worktree → that worktree's private gitdir (`.git/worktrees/<name>/`) → a *separate* store per worktree → **fails the requirement**.
  - `commondir()` → *"If the repository is a worktree, it is the parent repo's gitdir"* (git2 0.20, verified) → the canonical clone's `.git/`, shared by all worktrees.
  - Expose `commondir()` through `VcsBackend`.
- **Why one shared store is sound**: worktrees share a single object DB, so a given commit has the same `diffKey` (SHA) and the same file set in every worktree → the fold is identical regardless of which worktree you review from.
- Rejected: `path()` (per-worktree — fails requirement); global `~/.config/lumen/viewed.json` keyed by checkout path (clutter, breaks on move, and each worktree has a distinct path so it wouldn't share either).

### 4.2 Diff key (stable identity)
Derived from `DiffRefs` (`git.rs`):
- `Single(sha)` → resolved full `sha`
- `Range { from, to }` → `"{from_sha}..{to_sha}"` (resolve both refs to SHAs so branch movement doesn't alias)
- `RangeToWorkingTree`, `WorkingTree` → **None** → persistence disabled for that run

### 4.3 Schema (`viewed.json`, versioned)
```json
{
  "version": 1,
  "entries": {
    "<diffKey>": {
      "files": ["lib/Foo.cs", "lib/Bar.cs"],
      "hunks": { "lib/Foo.cs": [0, 2, 5] }
    }
  }
}
```
- Track by **filename**, never index — `viewed_files` is `HashSet<usize>` at runtime, but indices shift with `-f` filters, added/deleted files, and ordering. Map filename↔index at load/save.
- Hunk indices are positional but stable for a fixed commit/range (content is fixed), so storing indices is safe here.

### 4.4 New module — `src/command/diff/viewed_store.rs`
Keep it pure-data + thin I/O; surface the side effects at the call sites (per repo guideline):
```
ViewedEntry { files: HashSet<String>, hunks: HashMap<String, HashSet<usize>> }
diff_key(refs: &DiffRefs, backend) -> Option<String>     // pure-ish (resolves SHAs)
load(common_dir, key) -> ViewedEntry                      // read+parse; missing/corrupt → empty
save(common_dir, key, &ViewedEntry)                       // temp-file + atomic rename; common_dir = backend.commondir()
```
- Corrupt/old-version file → treat as empty (never hard-fail a diff over persistence).
- `save` writes whole file (small) via `write tmp + rename` for crash safety; last-write-wins across concurrent lumen instances is acceptable.

## 5. Wiring (skeleton callstack)

```
run_app_internal(options, pr_info, file_diffs, backend)        app.rs:265
├─ guard: pr_info.is_some() → skip local store (server-side already)  :333
├─ refs = DiffRefs::from_options(&options, backend)             rebuilt here — NOT passed into run_app_internal (git.rs:42)
├─ key  = viewed_store::diff_key(&refs, backend)                DiffRefs (git.rs:30); None for working-tree ⇒ feature off
├─ cdir = backend.commondir()                                   → shared across worktrees (NOT path())
├─ if Some(key):                                                load once, before the draw loop
│   ├─ entry = viewed_store::load(cdir, key)
│   ├─ state.viewed_files  = entry.files ↦ indices (match on file_diffs[].filename)   :288 (replaces empty init)
│   └─ state.viewed_hunks  = entry.hunks (filename-keyed, copied as-is)               :289
└─ event loop:
   ├─ toggle file viewed                                        app.rs:~1653
   │   └─ side effect: viewed_store::save(cdir, key, snapshot(state))   ← new, gated on Some(key)
   └─ toggle hunk viewed (`m`)                                  app.rs:~1725
       └─ side effect: viewed_store::save(cdir, key, snapshot(state))   ← new, gated on Some(key)
```
- `snapshot(state)` maps current `viewed_files` indices back to filenames + copies `viewed_hunks`.
- Save on every toggle (cheap, crash-safe) rather than on quit only — avoids losing state on a crash/kill (we saw lumen leave zombies on Windows).

## 6. Edge cases & decisions
- **Working-tree diffs**: feature disabled (no stable key). Surface nothing; just don't load/save.
- **Worktrees**: shared by construction via `commondir()` (§4.1) — review a commit in worktree A, see it viewed in worktree B.
- **`-f` file filter / file reordering**: filename-keyed store immune to it; indices recomputed at load.
- **Concurrent writers** (two worktrees, same commit, at once): last-write-wins via temp-file+rename — no corruption; a simultaneous toggle in the other process can be lost. Fine for v1.
- **`--stacked`**: lumen already keeps `stacked_viewed_files: HashMap<commitSHA, HashSet<filename>>` (`state.rs:173-174`) — the same `commit → filenames` shape, in-memory. Reuse/generalize that, don't add a parallel structure.

## 7. Testing (hermetic, temp dir as git-dir)
- `diff_key`: `Single`→sha, `Range`→`a..b`, working-tree→`None`.
- `load`/`save` round-trip; missing file → empty; corrupt JSON → empty (no panic); version bump handling.
- filename→index remap when file set changes between sessions (drop a stale filename, keep the rest).
- save is atomic (no partial file on simulated failure).

## 8. Implementation order
1. `viewed_store.rs`: schema, `load`/`save` (temp+rename), `diff_key`. + unit tests.
2. Expose `commondir()` on `VcsBackend` (libgit2 `repo.commondir()` — shared across worktrees; **not** `path()`).
3. Load at `run_app_internal` startup (non-PR, `Some(key)`); populate `viewed_files`/`viewed_hunks`.
4. Save at the two toggle sites (`app.rs:~1653`, `:~1725`), gated on `Some(key)`.

## 9. Effort / risk
- **Size**: small–medium. The only fiddly parts are SHA-resolution for the key and the filename↔index mapping.
- **Risk to existing behavior**: low — purely additive; PR path untouched; any persistence error degrades to "no memory," never breaks the diff.

## 10. Decisions
- Store: `<common-git-dir>/lumen/viewed.json` via `commondir()` (shared across worktrees).
- Granularity: file + hunk.
- Save: on every toggle.
