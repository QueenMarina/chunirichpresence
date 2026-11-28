# Changelog

## 0.4.3 - 2026-11-28

- Added CHUNITHM Mate song, difficulty, and player-rating hook targets while retaining older targets.
- Fixed play-state address detection and preserved CPU flags across hook callbacks.
- Resolved overlapping hook signatures before installing any detours.
- Replaced external song JSON downloads with checked reads of the game's song database for titles, artists, and chart levels.
- Removed unsafe song and chart helper calls that could crash the game when a song started. Invalid or unavailable metadata falls back to generic playing presence.
- Added Windows x86 regression tests for hook execution, invalid metadata, and bounded database traversal; validated hook and database resolution against local Mate and XVerseX executables.

## 0.4.2 - 2026-06-16

- Fixed the player rating hook for Chunithm 2.47 by adding the updated player-rating signature and fallback RVA.

## 0.4.1 - 2026-06-16

- Fixed the player rating hook for Chunithm XVerseX by adding the updated player-rating signature and fallback RVA.
