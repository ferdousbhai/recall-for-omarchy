Recall for Omarchy v0.7.5 stops a file that grew from being embedded whole again, which kept the GPU busy for minutes and made the desktop sluggish.

- A document or code file that changes now sends only its new passages to the model. The chunks it still has keep the vectors they had. Before, the whole file was embedded again, so a chat export or a log that gains a few lines a day cost its whole history each time: a 747-chunk chat with two new messages now sends one chunk to the model, not 747.
- When nothing in a changed file is new, the model isn't started at all.
- Indexes are kept as they are: nothing embeds again after this update.

Based on pdstn12/Recall (MIT), inspired by ARahim3/DigUp.
