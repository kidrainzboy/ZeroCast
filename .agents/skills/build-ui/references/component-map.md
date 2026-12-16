# shadcn component to egui widget

Every widget lives in `shadcn_egui::components::<module>`. Builders go
through `ui.add(..)` and return an `egui::Response`. The markers are the
`cn-*` classes of the style CSS whose recipes the widget reads. Every
component also takes `.variant(..)` with an app variant (SKILL.md, "App
variants"), and its parts follow it. A widget is disabled by its `Ui`,
as an egui widget: `ui.add_enabled(false, widget)`, or
`ui.add_enabled_ui(false, |ui| ..)` and `ui.disable()` for an area; a
leaf widget has no `.enabled(..)` setter of its own.

| shadcn | shadcn-egui |
|---|---|
| `<Button variant size>` | `shadcn_egui::components::button::Button::new(text)` with `.variant(ButtonVariant::…)` (`Default`, `Outline`, `Secondary`, `Ghost`, `Destructive`, `Link`), `.size(ButtonSize::…)` (`Xs`, `Sm`, `Default`, `Lg`, `Icon`, `IconXs`, `IconSm`, `IconLg`), `.expanded(..)` (aria-expanded), `.invalid(..)` (aria-invalid), `.has_popup(..)` (aria-haspopup). Markers: `cn-button`, `cn-button-variant-*`, `cn-button-size-*` |
| `<Button><Mic />Mute</Button>` | `Button::new("Mute").icon(MIC)` (`data-icon="inline-start"`), `.icon_end(MIC)` (`inline-end`). Icon only: `.size(ButtonSize::Icon)`; the text becomes the accessible name |
| `<Button><Spinner data-icon="inline-start" />Saving</Button>`, the same in `<Badge>` | `Button::new("Saving").icon(Glyph::Spinner)` (`shadcn_egui::components::icon::Glyph`), `.icon_end(Glyph::Spinner)`; `Badge` takes the same. The spinner keeps its own size in a button and takes the badge's icon size (`[&>svg]:size-3!`), turns in the widget's colour, and reports a status node named "Loading" inside the widget |
| `<Badge variant>` | `shadcn_egui::components::badge::Badge::new(text)` with `.variant(BadgeVariant::…)` (`Default`, `Secondary`, `Destructive`, `Outline`, `Ghost`, `Link`), `.icon(..)`, `.icon_end(..)`; or `badge(ui, text, variant)`. Markers: `cn-badge`, `cn-badge-variant-*` |
| `<Input>` | `shadcn_egui::components::input::Input::new(&mut text)` (any egui `TextBuffer`, as `TextEdit::singleline`) with `.hint(..)` (placeholder; egui's hint types: text, `RichText`, an image), `.password(..)`, `.max_width(..)`, `.id_salt(..)`, `.invalid(..)` (aria-invalid), `.monospace(true)` (`font-mono`: text and placeholder in egui's `FontFamily::Monospace` at the field's size). Not offered: `type="file"` (a file dialog needs a dependency; open one from a Button). Marker: `cn-input` |
| `<Textarea>` | `shadcn_egui::components::textarea::Textarea::new(&mut text)` with `.hint_text(..)` (placeholder), `.desired_width(..)` (default `Metrics::field_max_width`, `f32::INFINITY` fills), `.id_salt(..)`, `.invalid(..)` (aria-invalid), `.monospace(true)` (`font-mono`: text, hint and line height in egui's `FontFamily::Monospace` at the field's size); or `textarea(ui, &mut text)`. `.show(ui)` returns egui's `TextEditOutput`. Grows with its text from the style's minimum height (`field-sizing-content`), no resize handle; Enter starts a line, Tab moves the focus on. Disable it with `ui.add_enabled(false, ..)`. Marker: `cn-textarea` |
| `<Field.Field orientation>` + Label/Title/Description/Error/Content, `<Field.Set>` + Legend, `<Field.Group>`, `<Field.Separator>` | `shadcn_egui::components::field::Field::new().label(..).description(..).show(ui, \|ui\| ..)`, setters `.title(..)`, `.error(msg)` (each call adds a message; one shows as text, several as a list), `.invalid(..)` (`data-invalid`), `.horizontal()` / `.orientation(..)`, `.responsive(true)` (horizontal in a `FieldGroup` at least 448 wide), `.variant(..)`, `.id_salt(..)`. The setters draw label, closure, description, error in that order; other orders call the parts in the closure: `field_label`, `field_title`, `field_description`, `field_error`, `field_content(ui, \|ui\| ..)`. Each closure widget is one child, the field's gap apart; a vertical field gives each its width. In a horizontal field the label takes what a Select leaves (`w-fit`), and shares the row with an Input, Textarea or Slider (`w-full`). The field's `invalid` and its label reach its crate controls (Input, Textarea, Checkbox, Switch, Select, Button; their own `.invalid(..)` wins), a label press toggles, focuses or clicks the control (a Button leaves the label to a later control of another kind), and the field's destructive text colours the label and the typed value. A disabled `Ui` fades label and title only. `FieldSet::new().legend(..).description(..).show(..)`, `FieldLegend::new(..).variant(FieldLegendVariant::Label)`, `FieldGroup::new().show(..)`, `ui.add(FieldSeparator::new().content("Or"))`, choice cards `FieldLabel::choice_card().show(ui, \|ui\| Field::new()..)`. Demo classes (`font-normal` labels, a `gap-3` group) are app variants (`FieldVariant`, `FieldSetVariant`, `FieldGroupVariant`). Markers: `cn-field*` |
| `<Label>` | `shadcn_egui::components::label::label(ui, text)`, or `Label::new(text)`; `ui.add_enabled(false, Label::new(text))` draws it as the label of a disabled peer (`peer-disabled:opacity-50`); in a Field, a label after a checkbox or switch in the same `Ui` (row) fades by itself when that control is disabled with `ui.add_enabled(false, ..)`, but not when it sits in an `add_enabled_ui` wrapper, which opens a new `Ui`. Marker: `cn-label` |
| description text, `<p class="text-sm text-muted-foreground">` | In a Field: `.description(..)` on the field, or `shadcn_egui::components::field::field_description(ui, text)` in its closure (`cn-field-description`). Elsewhere the muted paragraph is your own text, not a part of any component: `TextLook::resolve(ui, &[&recipe], state).label(ui, text, TextWrapMode::Wrap)` with `Recipe { text_size: Prop::fixed(TextSize::Sm), text: Prop::fixed(Paint::Role(Role::MutedForeground, 1.0)), ..Recipe::default() }` (see the text row below) |
| `<Label for="x">` + control | In a Field a `label` or `field_label` names the field's first crate control by itself, and a press on it toggles, focuses or opens that control. Elsewhere, name the control after the label: `let l = label(ui, "Email"); ui.add(Input::new(&mut s)).labelled_by(l.id);` (egui's `Response::labelled_by`). Switch, Checkbox and Select have no accessible name of their own (a Select reports its shown text as the value), so do this for each of them |
| `<Card size>` + Header/Title/Description/Action/Content/Footer | `shadcn_egui::components::card::Card::new().size(CardSize::Sm).footer(\|ui\| ..).show(ui, \|ui\| ..)`. Inside: `card_header(ui, title, description)`, `card_header_with_action(ui, title, description, \|ui\| ..)`, `card_content(ui, \|ui\| ..)`, `card_title(ui, text)`, `card_description(ui, text)`. Your own widgets between sections count as one more `card_content`. `card_content` adds only the style's `cn-card-content` gap, which only vega sets (nova, maia, lyra, mira, luma and rhea leave it out): wrap its children in `layout::vstack(ui, GAP, ..)` with the design's gap. The card fills the available width of a column; in a crate row (`layout::row`, `wrap_row`, `space_between`) it is as wide as its content and shrinks as a `vstack` does, as upstream's card, which sets no width, does in a flex row. Being `overflow-hidden` upstream, it shrinks below its longest word and clips content wider than itself, in a row as in a column. Markers: `cn-card`, `cn-card-header`, `cn-card-title`, `cn-card-description`, `cn-card-action`, `cn-card-content`, `cn-card-footer` |
| `<Alert variant>` + `<svg>`/Title/Description/Action | `ui.add(shadcn_egui::components::alert::Alert::new().icon(lucide::CIRCLE_ALERT).title(..).description(..))` with `.variant(AlertVariant::Destructive)`; with caller content `Alert::new().title(..).show(ui, \|ui\| ..)`, whose closure holds the parts in upstream's order: `alert_title(ui, text)`, `alert_description(ui, text)`, your own widgets (one row in the description's slot, in its muted look, stacked with no gap), then `alert_action(ui, \|ui\| ..)` (top right, at the style's `cn-alert-action` inset, `top-2.5 right-3` in vega; the alert reserves `pr-18` for it from the next pass on). Fills the `Ui`'s width (`w-full`): put it in a narrower `Ui` for the docs' `max-w-md`. `.id_salt(..)` where two alerts' parts change between passes. Demo colours (`alert-colors`) are an app variant with app colours. Reports `role="alert"`. Markers: `cn-alert`, `cn-alert-variant-*`, `cn-alert-title`, `cn-alert-description`, `cn-alert-action` |
| `<Tabs>` + List/Trigger | `shadcn_egui::components::tabs::tab_bar(ui, &mut active, &labels)`, or `Tabs::new(&mut active, &labels)` with `.variant(TabsVariant::Line)`, `.width(f32::INFINITY)` for `<TabsList class="w-full">` (or a width in points; the triggers share it as `flex-1`); the content sits `Tabs::content_gap(ui)` below (`layout::vstack(ui, Tabs::content_gap(ui), ..)`). `.orientation(shadcn_egui::Orientation::Vertical)` stacks the triggers in a column as wide as the widest, labels at the start, Up/Down move the selection and the line variant's bar is on the right; the content goes beside it, the list at the top: `layout::row_top(ui, Tabs::content_gap(ui), \|ui\| { ui.add(tabs); layout::vstack(ui, 0.0, \|ui\| ..); })`. A content box as high as the list (the demo's bordered `div`) reads `layout::stretch_height(ui)` in the row, before its frame. The list reports `role="tablist"` with its orientation, each trigger `role="tab"` with its selected state. Markers: `cn-tabs`, `cn-tabs-list`, `cn-tabs-list-variant-default`, `cn-tabs-list-variant-line`, `cn-tabs-trigger` (its line underline is the `tabs_trigger_after` recipe), `cn-tabs-content` |
| `<Switch size>` | `shadcn_egui::components::switch::toggle(ui, &mut on)`, or `Switch::new(&mut on)` with `.size(SwitchSize::Sm)`, `.invalid(..)`. Markers: `cn-switch`, `cn-switch-thumb` |
| `<Checkbox>` | `shadcn_egui::components::checkbox::checkbox(ui, &mut checked)`, or `Checkbox::new(&mut checked)` with `.invalid(..)`. No indeterminate state. Markers: `cn-checkbox`, `cn-checkbox-indicator` |
| `<Slider orientation>` | `shadcn_egui::components::slider::Slider::new(&mut v, 0.0..=100.0)` with `.step(5.0)`, `.vertical()` / `.orientation(shadcn_egui::Orientation::Vertical)`, `.label(..)`. One thumb. Markers: `cn-slider`, `cn-slider-track`, `cn-slider-range`, `cn-slider-thumb` |
| `<Select>` + Trigger/Content/Item | `shadcn_egui::components::select::Select::new("id", &mut index, &options)` with `.size(SelectSize::Sm)`, `.placeholder(..)`, `.invalid(..)`, `.width(..)`, `.side_offset(..)` (gap between trigger and list, default 4); or `select(ui, "id", &mut index, &options)`, which returns whether the choice changed. Markers: `cn-select-trigger`, `cn-select-trigger-icon`, `cn-select-content`, `cn-select-group` (its padding frames the rows), `cn-select-item`, `cn-select-item-indicator`. Not offered (options-list API): `cn-select-label`, `cn-select-separator`, per-option disabled; `cn-select-scroll-*` are resolved but unused: the list scrolls in the crate `ScrollArea`, with its bar, where upstream has scroll buttons |
| `<Progress value max>` | `shadcn_egui::components::progress::progress(ui, fraction)`, or `ui.add(Progress::from_value(value, max))` (`Progress::new(fraction)` for `0.0..=1.0`) with `.desired_width(..)` (a width in points, capped by the room; fills by default, as `w-full`; a `w-[60%]` class is `.desired_width(ui.available_width() * 0.6)`). No text of its own: put a label next to it. Not egui's `ProgressBar`, which keeps egui's look. Markers: `cn-progress` (the track), `cn-progress-indicator` |
| `<Spinner>` | `shadcn_egui::components::spinner::spinner(ui)`, or `ui.add(Spinner::new())` with `.size(..)` (`size-8` is `.size(32.0)`), `.color(..)` (default: the `Ui`'s text colour, as `currentColor`), `.alt_text(..)` (`aria-label`, default "Loading"). The theme's `loader` icon (`Theme::icons.loader`), turning once a second while visible; it stands still under `animation_time == 0`. Not egui's `ui.spinner()`, which keeps egui's arc and colours. A spinner with another icon (`spinner-custom`) is that icon in an `IconView`: not offered as a turning one. Reports `role="status"`. No marker: the `spinner` recipe (`data-slot`) |
| `<ScrollArea orientation>` (root `class="h-72 w-48 rounded-md border"`) | `shadcn_egui::components::scroll_area::ScrollArea::vertical().max_height(286.0).show(ui, \|ui\| ..)` (`::horizontal()`, `::both()` for the orientation), with egui's setters `.max_width(..)`, `.auto_shrink(..)`, `.stick_to_bottom(..)`, `.id_salt(..)`, plus `.variant(..)`; `.show_rows(..)` for long lists. Returns egui's `ScrollAreaOutput`. The root's size and `rounded-md border` are the caller's `egui::Frame` around it (subtract the 1 px border from `h-72`/`w-48`). Bars show while the pointer is over an overflowing axis and hide 600 ms after it leaves; an overflowing area with nothing focusable is a Tab stop that scrolls by keys, also in a disabled `Ui`, where the wheel, the thumb and a touch drag scroll it too. Use it, not `egui::ScrollArea`, wherever upstream scrolls: egui's keeps egui's bar colours. Content is clipped to a rectangle, not the root's radius, as egui clips only to rectangles (Card's clip is the same). Not offered: `type` other than `hover`, `scrollHideDelay`. Markers: `cn-scroll-area`, `cn-scroll-area-viewport` (focus ring), `cn-scroll-area-scrollbar`, `cn-scroll-area-thumb` |
| `<Separator>` | `shadcn_egui::components::separator::separator(ui)`, or `ui.add(Separator::new())` with `.vertical()` (`.orientation(shadcn_egui::Orientation::Vertical)`). No marker: the `separator` recipe (`data-slot`); its colour is `separator.bg`, its thickness `separator.height` (horizontal) or `separator.width` (vertical), `Metrics.border` where the recipe sets none |
| `<Dialog>` + Header/Title/Description/Footer | `shadcn_egui::components::dialog::Dialog::new("id", "Title")` with `.description(..)`, `.width(..)`, `.backdrop(..)`, `.show_close_button(..)`, then `.show(ctx, &mut open, \|ui\| { ..; footer(ui, \|ui\| { secondary; primary }) })`. Your own widgets before the footer are one block: they stack with no gap, the dialog's gap from the header and footer; wrap them in `layout::vstack(ui, GAP, ..)` for the design's gap (upstream's demos use a field group). Closes on Esc, a backdrop click or the close button; the footer shows its actions right-aligned in the order the code adds them (primary last); in a window narrower than `sm` (640) it stacks them full width, the primary on top; in nova its muted strip reaches the panel edges. The width is the style's `sm:max-w-*`, capped to the window minus 32. The overlay blur is not drawn. Markers: `cn-dialog-overlay`, `cn-dialog-content`, `cn-dialog-close`, `cn-dialog-header`, `cn-dialog-footer`, `cn-dialog-title`, `cn-dialog-description` |
| `<Popover>` + Trigger/Content | `let t = ui.add(Button::new("Open")); shadcn_egui::components::popover::Popover::new(&t).width(..).side_offset(..).show(\|ui\| ..)`; `side_offset` is the gap between the trigger and the popup, default 4. A click on the trigger toggles it; Esc or a click outside closes it. `popover_header(ui, title, description)` inside. Your own widgets are one block: they stack with no gap, the popover's gap from the header; wrap them in `layout::vstack(ui, GAP, ..)` for the design's gap. Markers: `cn-popover-content`, `cn-popover-header`, `cn-popover-title`, `cn-popover-description` |
| `<Tooltip>` | `shadcn_egui::components::tooltip::tooltip(ui.add(..), "text")`, or `Tooltip::new(&resp).show(ui, \|ui\| ..)` for other content; text inside takes the tooltip's look. Markers: `cn-tooltip-content`, `cn-tooltip-arrow` |
| `<Kbd>` + `<Kbd.Group>` | `shadcn_egui::components::kbd::kbd(ui, "Ctrl")`, or `ui.add(Kbd::new(content))` with any `IntoAtoms` content (text, `IconAtom`s); `Kbd::icon_only(icon, name)` for an icon alone, `name` its accessible name. A shortcut of several keys: `KbdGroup::new().show(ui, \|ui\| ..)`, which lays its chips and any text between them out in one row (plain text such as a `+` as body text: `TextLook::resolve(ui, &[], State::NONE).label(ui, "+", TextWrapMode::Extend)`, centred on the chips as in the browser; `ui.label` sits low); its `.variant(..)` reaches the chips. A chip in a tooltip does not yet take the tooltip's look. Markers: `cn-kbd`, `cn-kbd-group` |
| Inline code (`<code class="relative rounded bg-muted px-[0.3rem] py-[0.2rem] font-mono text-sm font-semibold">`, the typography example) | `egui::RichText::new(text).code()` in any label; `Theme::apply` styles egui's `Visuals::code` from the style's `typography_inline_code` recipe: the `bg-muted` fill, 4 px corners (bare `rounded` is Tailwind's fixed 0.25rem, not the theme radius), padding rounded to whole points (5 px left and right, which take layout space; 3 px above and below, which do not). Not expressed: `font-semibold` and `text-sm` (egui code text has no weight or size of its own; it is `TextStyle::Monospace`, `Metrics.text_mono`) |
| `<Avatar size>` + Image/Fallback/Badge, `<Avatar.Group>` + GroupCount | `shadcn_egui::components::avatar::Avatar::new("CN")` (the fallback; text and icons in one row) or `Avatar::icon_only(icon, name)`, with `.image(src)` (a uri an installed egui image loader reads, or `(uri, bytes)`; not a texture: the inner border blends with the image's pixels), `.alt_text(..)`, `.size(AvatarSize::…)` (`Sm`, `Default`, `Lg`), `.badge(AvatarBadge::new().icon(..))`. The fallback shows until the image has loaded and when it fails. A group: `AvatarGroup::new().show(ui, \|ui\| ..)` with avatars and `avatar_group_count(ui, "+3")` (or `AvatarGroupCount::icon_only(icon, name)`), which takes the size of the group's largest or smallest avatar; `.id_salt(..)` for two groups in one `Ui` whose avatars change. A demo's badge colour (`bg-green-600`) is an app variant with an app colour; the demos' `grayscale` class is not offered. Markers: `cn-avatar` (its `after:` border is `avatar_after`), `cn-avatar-image`, `cn-avatar-fallback`, `cn-avatar-badge`, `cn-avatar-group`, `cn-avatar-group-count` |
| `<Item variant size>` + Media/Content/Title/Description/Actions/Header/Footer, `<ItemGroup>` + `<ItemSeparator>` | `shadcn_egui::components::item::Item::new()` with `.title(..)`, `.description(..)` (clamped at the style's line count), one media setter: `.icon(lucide::INBOX)` or `.icon(Glyph::Spinner)` (`variant="icon"`), `.image(src)` with `.alt_text(..)` (`variant="image"`: the item size's square, the picture cropped to fill it), or `.media(\|ui\| ..)` (an avatar); `.variant(ItemVariant::…)` (`Default`, `Outline`, `Muted`), `.size(ItemSize::…)` (`Default`, `Sm`, `Xs`). `.show(ui, \|ui\| ..)`: the closure is the actions row at the line's end; `item_header(ui, \|ui\| ..)` first and `item_footer(ui, \|ui\| ..)` last in it put a row above or below, its widgets spread (`justify-between`). `ui.add(item)` for an item without actions. A link (`asChild` with `<a>`): `.link(true)`, the style's hover fill, Enter, `clicked()` opens the target; a button: `.sense(Sense::click())`; `.selected(..)` (`aria-selected`) draws no look of its own. A group: `ItemGroup::new().show(ui, \|ui\| ..)` with items and `item_separator(ui)`; `.variant(..)` reaches the items that name none; its gap follows the items' size only, not other sized widgets inside them. `.id_salt(..)` for items or groups whose parts change between passes. Markers: `cn-item`, `cn-item-variant-*`, `cn-item-size-*`, `cn-item-media`, `cn-item-media-variant-*`, `cn-item-content`, `cn-item-title`, `cn-item-description`, `cn-item-actions`, `cn-item-header`, `cn-item-footer`, `cn-item-group`, `cn-item-separator` |
| Lucide `<Mic />` | `shadcn_egui::components::icon::IconView::new(&shadcn_egui::icons::lucide::MIC)` with `.size(..)`, `.color(..)`; `paint_icon(painter, rect, icon, color, stroke)` for custom widgets. See `icons.md` |
| An icon inside `IntoAtoms` content (`egui::Button`, a crate widget's content) | `shadcn_egui::components::icon_atom::IconAtom::new(icon)`, with `.size(..)` and `.tint(..)`. Without a size it is a crate widget's icon size (12 px in a `Kbd`), `Metrics::icon` in a plain egui widget. Without a tint it draws in the theme's text colour, and a crate widget draws it in its state colour, as its `.icon` slot; a tinted one keeps its colour everywhere. A text colour a host `Ui` overrides does not reach an untinted atom in a plain egui widget (egui gives image atoms no `Ui` colour), so tint it there. Needs `Theme::apply` |
| `transition-*` (`transition-all duration-200 ease-in-out`) on a value of your own widget | `shadcn_egui::components::motion::transition(ui.ctx(), id, target, &stack, Transition::OTHER, state)` with the part's recipe stack: the value moves over the recipe's `duration` along its `easing` (150 ms `ease-in-out` where it sets none) when its `transition` names the property, and jumps under `animation_time == 0` |
| Text of an app's own part in a recipe's look (`text-*`, `leading-*`, `font-*`, text colour) | `shadcn_egui::components::text::TextLook::resolve(ui, &recipes, state)`, then `.label(ui, text, wrap)` for an egui label, or `.layout(ui, text, wrap, width)` and `TextBlock::paint(painter, line_top_left, look.resolved_color(ui))` for painted text; the block is as tall as its line boxes and each baseline sits where the browser puts it. Letters are spaced and kerned as in Chrome, and lines break where Chrome breaks them, both for normal wrapping and for `text-balance` / `text-pretty` (the recipe's `text_wrap`: `TextWrap::Balance`, `TextWrap::Pretty`). Crate text draws no ligatures or contextual alternates: "fi" stays two letters where the browser joins them. `.heading(true)` for `cn-font-heading`, `.leading(Leading::Field)` for a text-entry field. `content_scope(ui, &look, \|ui\| ..)` hands a container's text size, line height, colour, weight, letter spacing and upper case to its content |

Not yet ported: RadioGroup, Tags or Chips, Menubar, Table, DropdownMenu,
Accordion, gradients. Port a missing one with `shadcn-egui:port-component`
before using it; do not paint it ad hoc in the screen.

```rust
use shadcn_egui::components::kbd::{kbd, KbdGroup};
use shadcn_egui::components::text::TextLook;
use shadcn_egui::style::State;

fn shortcut(ui: &mut egui::Ui) {
    KbdGroup::new().show(ui, |ui| {
        kbd(ui, "Ctrl");
        TextLook::resolve(ui, &[], State::NONE).label(ui, "+", egui::TextWrapMode::Extend);
        kbd(ui, "B");
    });
}
```

```rust
use shadcn_egui::components::checkbox::Checkbox;
use shadcn_egui::components::field::{field_label, Field, FieldGroup, FieldSeparator, FieldSet};
use shadcn_egui::components::input::Input;

fn payment(ui: &mut egui::Ui, name: &mut String, same: &mut bool, missing: bool) {
    FieldGroup::new().show(ui, |ui| {
        FieldSet::new()
            .legend("Payment Method")
            .description("All transactions are secure and encrypted")
            .show(ui, |ui| {
                let field = Field::new().label("Name on Card");
                let field = if missing { field.error("Enter the name on your card.") } else { field };
                field.show(ui, |ui| ui.add(Input::new(name).hint("Evil Rabbit")));
            });
        ui.add(FieldSeparator::new());
        Field::new().horizontal().show(ui, |ui| {
            ui.add(Checkbox::new(same));
            field_label(ui, "Same as shipping address");
        });
    });
}
```

`class="font-mono"` on an Input or a Textarea is `.monospace(true)`:

```rust
use shadcn_egui::components::field::Field;
use shadcn_egui::components::input::Input;
use shadcn_egui::components::textarea::Textarea;

fn tunnel(ui: &mut egui::Ui, config: &mut String, port: &mut String) {
    Field::new().label("Configuration").show(ui, |ui| {
        ui.add(Textarea::new(config).monospace(true).hint_text("[Interface]"))
    });
    Field::new().label("Listen port").show(ui, |ui| {
        ui.add(Input::new(port).monospace(true).hint("51820"))
    });
}
```

```rust
use shadcn_egui::components::alert::{alert_action, Alert, AlertVariant};
use shadcn_egui::components::badge::{Badge, BadgeVariant};
use shadcn_egui::components::button::{Button, ButtonSize};
use shadcn_egui::components::switch::Switch;
use shadcn_egui::icons::lucide;

fn row(ui: &mut egui::Ui, on: &mut bool) {
    ui.add(Badge::new("Beta").variant(BadgeVariant::Secondary));
    ui.add(Switch::new(on));
}

fn alerts(ui: &mut egui::Ui) -> bool {
    ui.add(
        Alert::new()
            .variant(AlertVariant::Destructive)
            .icon(lucide::CIRCLE_ALERT)
            .title("Payment failed")
            .description("Your payment could not be processed."),
    );
    Alert::new()
        .title("Dark mode is now available")
        .description("Enable it under your profile settings to get started.")
        .show(ui, |ui| {
            alert_action(ui, |ui| ui.add(Button::new("Enable").size(ButtonSize::Xs)).clicked())
                .inner
        })
        .inner
}
```

```rust
use shadcn_egui::components::avatar::Avatar;
use shadcn_egui::components::button::{Button, ButtonSize};
use shadcn_egui::components::item::{item_separator, Item, ItemGroup, ItemVariant};
use shadcn_egui::icons::lucide;

fn people(ui: &mut egui::Ui) {
    Item::new()
        .variant(ItemVariant::Outline)
        .icon(lucide::SHIELD_ALERT)
        .title("Security Alert")
        .description("New login detected from unknown device.")
        .show(ui, |ui| ui.add(Button::new("Review").size(ButtonSize::Sm)));
    ItemGroup::new().show(ui, |ui| {
        for (i, name) in ["shadcn", "maxleiter"].into_iter().enumerate() {
            if i > 0 {
                item_separator(ui);
            }
            Item::new()
                .media(move |ui| {
                    ui.add(Avatar::new(&name[..1]));
                })
                .title(name)
                .show(ui, |_| ());
        }
    });
}
```
