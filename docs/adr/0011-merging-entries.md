# ADR 0011: Merging entries

Status: accepted (protocol 13, migration 0009)

## Context

The same game, show, movie, artist or application is sometimes recorded
under two subjects: a game found once by its executable and once by Game
Lobby, a renamed executable, a film once as a file and once as an online
video, a show named differently by two services. The user wants both to
count as one, for the time already recorded and for the time to come, and
wants to be able to undo it.

## Decision

A table `subject_merges(subject_id, into_subject_id, merged_utc_ms)`: the
subject `subject_id` counts as `into_subject_id`. Nothing else changes.
Spans, views, corrections and subjects stay exactly as recorded; trackers,
imports, mirrors and the dedup of Trakt / Spotify / Last.fm keep resolving
and writing the original subjects. Every read resolves the merge:

* `activity_effective` (recreated) gives the span's `subject_id` after the
  correction **and** the merge, plus `unmerged_subject_id` (after the
  correction only). The Trakt estimate check keeps comparing unmerged
  subjects. A view `subject_effective` gives each subject's target and
  effective exclusion for lookups by id.
* The group of a media item (show, artist, album, podcast) is its own group
  resolved through the merges; groups only merge with their own kind.
  `media_views` rows resolve the same way.
* Games: a merged game's sessions and its linked executables' foreground
  time count under the target game; the target lists the members'
  executables. Both must count as games (no pending or rejected candidate).
* `list_subjects` leaves merged entries out; `merged_into` lists them.
  `SubjectRecord` carries `merged_into_subject_id` and `merged_count`.

Edits are two `edit_history` actions, run in one transaction each:
`merge {subject_id, into_subject_id}` and `separate {subject_id}`.

### Rules

* One level, no chains: a merged subject is never a target
  (`bad_request`); a subject already merged must be separated first
  (`conflict`). A subject that has members is not merged away
  (`bad_request`): its members must be separated first, or it is the one
  that stays. "Not a game" is refused for a game with members too.
* Kinds: the same kind, and movie with video (`mergeable_kinds`). Anything
  else is `bad_request`. The provisional game of a pending or rejected
  candidate is refused: its time must stay hidden until it is answered.
  Applications linked to games through `game_executables` merge normally
  (links are by executable key and are not touched).
* The target's name stays. Overlapping time of merged entries counts once
  wherever queries already take the union per subject.

### Exclusion

An entry is hidden while **it or the entry it is merged into** is excluded,
or while its own group (or that group's target) is excluded. So a merge can
only hide, never show: an excluded entry merged into a shown one stays
hidden, and a shown entry merged into an excluded one is hidden while
merged. Separating restores each entry's own state exactly, because no flag
was changed. The trackers get the same effective state live (the engine
re-sends the exclusion of every application and website whose effective
state changed after a merge, a separation or an exclusion), and at start-up
from `application_subjects` / `excluded_websites`. A merge deletes the
stored song covers it hides (through the target or the target's group), as
excluding does.

## Alternatives

* **Rewrite spans to the target** (or add span corrections): changes what
  was recorded, cannot be undone exactly once more spans arrive, and breaks
  the import mirrors and dedup, which match original subjects.
* **Re-point at write time** (trackers write to the target): only future
  time would follow, and the trackers would need the merge state.
* **Chains of merges**: needs recursive resolution in every query (cost on
  every span) and cycle checks.
* **Moving members along** when their target is merged: separating would no
  longer restore the former state, and a member hidden only by its excluded
  target could be shown by a later change to the new one.
* **Union of exclusion flags vs. the target's flag only**: the target's
  flag alone would show an excluded entry again after a merge, against the
  privacy rule.
