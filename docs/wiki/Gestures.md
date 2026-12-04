### Overview

There are several gestures in niri.

Also see the [gestures configuration](./Configuration:-Gestures.md) wiki page.

### Mouse

#### Interactive Move

<sup>Since: 0.1.10</sup>

By default, you can move windows by holding <kbd>Mod</kbd> and the left mouse button.
This is a regular bind now, so you can reassign it to a different mouse button or modifier combination with `move-window-interactively`.
The overview keeps its historical bare left-button move/select behavior unless you set `overview { mouse-drag-behavior "binds" }`.

You can customize the look of the window insertion preview in the [`insert-hint` layout config](./Configuration:-Layout.md#insert-hint).

<sup>Since: 25.01</sup> Right click while moving to toggle between floating and tiling layout to put the window into.

#### Interactive Resize

<sup>Since: 0.1.6</sup>

By default, you can resize windows by holding <kbd>Mod</kbd> and the right mouse button.
This is a regular bind now, so you can reassign it with `resize-window-interactively`.

#### Reset Window Height

<sup>Since: 0.1.6</sup>

If you double-click on a top or bottom tiled window resize edge, the window height will reset to automatic.

This works with both window-initiated resizes (when using client-side decorations), and niri-initiated <kbd>Mod</kbd> + right click resizes.

#### Toggle Full Width

<sup>Since: 0.1.6</sup>

If you double-click on a left or right tiled window resize edge, the column will expand to the full workspace width.

This works with both window-initiated resizes (when using client-side decorations), and niri-initiated <kbd>Mod</kbd> + right click resizes.

#### Horizontal View Movement

<sup>Since: 0.1.6</sup>

Move the view horizontally by default with <kbd>Mod</kbd> + middle mouse button (or the wheel) and dragging the mouse horizontally.
The mouse drag bind can be reassigned with `move-view-or-switch-workspace-interactively`.
In the overview, bare right drag remains the legacy horizontal pan by default; `mouse-drag-behavior "binds"` makes the bound button work there without <kbd>Mod</kbd>.

#### Workspace Switch

<sup>Since: 0.1.7</sup>

Switch workspaces by default with <kbd>Mod</kbd> + middle mouse button (or the wheel) and dragging the mouse vertically.
The mouse drag bind can be reassigned with `move-view-or-switch-workspace-interactively`.

#### Mirror Viewport Pan and Zoom

<sup>Since: own-patches</sup>

Mirror windows can also have mouse drag binds for viewport pan and zoom.
Bind `pan-window-mirror-interactively` to drag the mirrored contents directly, and `zoom-window-mirror-interactively` to change zoom with vertical drag while keeping the pressed source point anchored.

### Touchpad

#### Workspace Switch

Switch workspaces with three-finger vertical swipes.

#### Horizontal View Movement

Move the view horizontally with three-finger horizontal swipes.

#### Open and Close the Overview

<sup>Since: 25.05</sup>

Open and close the overview with a four-finger vertical swipe.

### Touchscreen

#### Interactive Move

<sup>Since: 0.1.10</sup>

You can move windows by holding <kbd>Mod</kbd> and dragging the window with your finger.

Dragging a tiled window horizontally will scroll the view instead.

You can customize the look of the window insertion preview in the [`insert-hint` layout config](./Configuration:-Layout.md#insert-hint).

<sup>Since: 25.11</sup> Tap with a second finger while moving to toggle between floating and tiling layout to put the window into.

#### Workspace Switch

<sup>Since: next release</sup>

Switch workspaces with a three-finger vertical swipe.

#### Horizontal View Movement

<sup>Since: next release</sup>

Move the view horizontally with a three-finger horizontal swipe.

#### Open and Close the Overview

<sup>Since: next release</sup>

Open the overview with a four-finger vertical swipe up, close it with a swipe down.

When the third finger lands, the window under the fingers gets its touch cancelled, and a swipe doesn't change the focus.
For this reason, a tap focuses a window when the finger lifts, rather than when it lands.

You can disable these swipes in the [`touchscreen-swipe` gestures config](./Configuration:-Gestures.md#touchscreen-swipe), for example to use apps with their own gestures for three or more fingers.

### Tablet

#### Interactive Move

<sup>Since: next release</sup>

You can move windows by holding <kbd>Mod</kbd> and dragging the window with a tablet pen.

Dragging a tiled window horizontally will scroll the view instead.

You can customize the look of the window insertion preview in the [`insert-hint` layout config](./Configuration:-Layout.md#insert-hint).

### All Pointing Devices

#### Drag-and-Drop Edge View Scroll

<sup>Since: 25.02</sup>

Scroll the tiling view when moving the mouse cursor against a monitor edge during drag-and-drop (DnD).
Also works on a touchscreen.

#### Drag-and-Drop Edge Workspace Switch

<sup>Since: 25.05</sup>

Scroll the workspaces up/down when moving the mouse cursor against a monitor edge during drag-and-drop (DnD) while in the overview.
Also works on a touchscreen.

#### Drag-and-Drop Hold to Activate

<sup>Since: 25.05</sup>

While drag-and-dropping, hold your mouse over a window to activate it.
This will bring a floating window to the top for example.

In the overview, you can also hold the mouse over a workspace to switch to it.

#### Hot Corner to Toggle the Overview

<sup>Since: 25.05</sup>

Put your mouse at the very top-left corner of a monitor to toggle the overview.
Also works during drag-and-dropping something.
