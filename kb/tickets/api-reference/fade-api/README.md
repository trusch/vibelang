---
title: Fade API
id: fade-api
status: open
tags:
- reference
labels:
  area: api
  topic: fade
created: 2026-03-11T08:36:06.527434686+01:00
updated: 2026-03-11T08:36:06.527434686+01:00
---

# Fade API

## Functions

- `fade("name")` → FadeBuilder — create a named fade

## FadeBuilder Methods

- `.on_voice("name")` → self — target a voice parameter
- `.on_group("name")` → self — target a group parameter
- `.on_effect("name")` → self — target an effect parameter
- `.param("key")` → self — which parameter to automate
- `.from(value)` → self — start value
- `.to(value)` → self — end value
- `.over(beats: float)` → self — explicit duration in quarter-note beats
- `.over_bars(n: int)` → self — retain a bar duration until publication
- `.apply()` → self — return the value; does not publish or start a fade
- `.start()` / `.launch()` → self — publish and request a standalone fade

For arrangement automation, pass the Fade builder to `.clip()`; its containing
Sequence `.apply()` / `.start()` publishes the fade config. A clip's start
positions the fade, while `.over()` / `.over_bars()` determines its duration;
the range end does not trim it. One bar is `numerator * 4 / denominator`
quarter-note beats, resolved at standalone start or containing Sequence
publication. Changing the signature alone does not rewrite published configs.

`.on_voice()` also accepts Voice, and `.on_effect()` also accepts Fx. The
effect must first be registered with **Fx `.apply()`**; Fade `.apply()` is a
different operation. See the complete
[meter/arrangement recipe](../sequence-api/README.md#meter-and-publication-recipe).
