Recall for Omarchy v0.7.2 follows Omarchy's language, rounding and palette.

- The panel is shown in Omarchy's language, changing live, with plurals and right-to-left layout. Its corners take the shell's rounding and its colours the whole theme palette.
- The command lines exit 0 or 1, with errors on stderr; the kind of failure is a string in the JSON error.
- Indexing resumes on an event, not a timer, and a write in flight finishes before the service stops.
- The installer writes pacman's configuration in one step and pins one signing key.
- The package refuses, as it is built, any program that would not load on an older Omarchy ring.

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
