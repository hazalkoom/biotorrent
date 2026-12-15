# UI design guidelines

## Visual direction

Modern minimal. Avoid copying qBittorrent's dense, legacy table-first experience. The home screen should immediately communicate what is downloading, what is queued, and whether bandwidth/quota settings are active.

## Main layout

- Compact left navigation: Overview, All downloads, Active, Completed, History, Settings.
- Main panel: searchable/filterable download list with clear status, name, progress, speed, size and ETA.
- Optional details pane or dedicated details screen for Files, Peers, Trackers, General and Activity.
- Primary add action always visible; support paste, file picker and drag/drop.
- Advanced torrent details stay out of the default main list.

## Interaction rules

- Pause/resume is a direct action; remove always offers a choice to keep or delete data.
- Stop, pause, remove and delete must have distinct labels and behavior.
- Queue/schedule/limit state should be visible without opening a deep settings page.
- Show unknown size/ETA as unknown, not zero.
- Use accessible labels and keyboard focus order; do not rely on color alone for status.
- Confirmation dialogs explain the consequence (for example, removing task vs deleting downloaded files).
- Avoid modal dialogs for routine actions; use inline forms/toasts where appropriate.

## Information hierarchy

Default view shows only high-value fields. Torrent details can expose peer IP, peer connection state, tracker list and piece map in advanced tabs. HTTP tasks should not show empty torrent-only fields.

## Themes and localization

- Define semantic color tokens for background, surfaces, text, muted text, border, accent, success, warning and error.
- Support dark and light themes from the start; do not hard-code colors inside every widget.
- Keep UI strings out of the domain layer. Use stable message keys so translation can be added later.
- English is the first shipped language. Arabic/right-to-left support is not promised yet, but layout should avoid assumptions that prevent it.
