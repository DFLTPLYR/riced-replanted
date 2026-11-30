---@meta

-- Editor definitions for the globals riced injects into a profile. Loaded by
-- lua-language-server through .luarc.json; never executed at runtime.
-- Keep in sync with src/lua/, src/file.rs, and API.md when the Lua API changes.

---Logs values at info level as `[lua]: information` on stderr.
---Uses Lua tostring and separates multiple values with tabs, like print.
---@class riced.Log
---@overload fun(...: any)
log = {}

---Logs values like `log`, but expands table arguments recursively.
---@param ... any
function log.table(...) end

---@class riced.Theme
---@field background string
---@field text string
---@field primary string
---@field secondary string
---@field success string
---@field warning string
---@field danger string

---@type riced.Theme
theme = {
	background = "",
	text = "",
	primary = "",
	secondary = "",
	success = "",
	warning = "",
	danger = "",
}

---@type { theme: riced.Theme }
config = {}

---@class iced.Element
---@field kind string

---@class iced.Event
---@field event string
---@field args any

---@class iced.ChangeTransition
---@field props? ("width"|"height"|"padding"|"opacity"|"size"|"spacing"|"color"|"value"|"girth"|"thickness"|"cell_size"|"total_size"|"background"|"text_color"|"border"|"shadow"|string)[] Animatable props; style states accept "<state>.<field>" and shaders "extraArgs.<name>"
---@field duration? integer
---@field easing? "linear"|"ease"|"in"|"out"|"in_out"|"ease_in"|"ease_out"|"ease_in_out"
---@field spring? "smooth"|"snappy"|"bouncy"|"instant"
---@field callback? fun(self: iced.Instance?): any

---@class iced.EventTransition
---@field duration? integer
---@field easing? "linear"|"ease"|"in"|"out"|"in_out"|"ease_in"|"ease_out"|"ease_in_out"
---@field spring? "smooth"|"snappy"|"bouncy"|"instant"
---@field from? {x?: number, y?: number, scale?: number}
---@field to? {x?: number, y?: number, scale?: number}
---@field callback? fun(self: iced.Instance?): any

---@class iced.Transition
---@field change? iced.ChangeTransition
---@field enter? iced.EventTransition
---@field exit? iced.EventTransition
---@field displaced? iced.EventTransition
---@field pointer_enter? iced.EventTransition
---@field pointer_exit? iced.EventTransition
---@field press? iced.EventTransition
---@field release? iced.EventTransition
---@field [string] iced.EventTransition

---@class iced.TransitionPreset
---@field duration? integer Shared timing; event fields take precedence.
---@field easing? "linear"|"ease"|"in"|"out"|"in_out"|"ease_in"|"ease_out"|"ease_in_out"
---@field spring? "smooth"|"snappy"|"bouncy"|"instant"
---@field change? iced.ChangeTransition
---@field enter? iced.EventTransition
---@field exit? iced.EventTransition
---@field displaced? iced.EventTransition
---@field pointer_enter? iced.EventTransition
---@field pointer_exit? iced.EventTransition
---@field press? iced.EventTransition
---@field release? iced.EventTransition
---@field [string] iced.EventTransition|iced.ChangeTransition|string|integer

---@class iced.Instance
---@field props table
---@field animate table<string, fun()>
---@field hovered boolean true while the pointer is over the instance's rendered bounds
---@field pressed boolean true between a left press inside it and the release
---@field active boolean true when neither hovered nor pressed

---@class iced.Font
---@field family? string
---@field weight? "thin"|"extra_light"|"light"|"normal"|"medium"|"semibold"|"bold"|"extra_bold"|"black"
---@field style? "normal"|"italic"|"oblique"
---@field stretch? string

---@class iced.Padding
---@field top? number
---@field right? number
---@field bottom? number
---@field left? number

---@class iced.Radius
---@field top_left? number
---@field top_right? number
---@field bottom_right? number
---@field bottom_left? number

---@class iced.Border
---@field color? string
---@field width? number
---@field radius? number|iced.Radius

---@class iced.Shadow
---@field color? string
---@field offset? { x: number, y: number }
---@field blur? number

---@class iced.Style
---@field background? string
---@field text_color? string
---@field border? iced.Border
---@field shadow? iced.Shadow
---@field icon_color? string
---@field dot_color? string
---@field placeholder? string
---@field selection? string
---@field handle? string
---@field foreground? string
---@field rail? string
---@field filled? string
---@field scroller? string
---@field handle_border? iced.Border
---@field active? iced.Style
---@field hovered? iced.Style
---@field pressed? iced.Style
---@field disabled? iced.Style
---@field focused? iced.Style
---@field dragged? iced.Style
---@field opened? iced.Style

---@class iced.RuleStyle
---@field color? string
---@field radius? number|iced.Radius
---@field snap? boolean

---@class iced.ProgressStyle
---@field background? string
---@field bar? string
---@field border? iced.Border

---@class iced.QrStyle
---@field cell? string
---@field background? string

---@class iced.MarkdownStyle
---@field link_color? string
---@field inline_code_color? string

---@class iced.PaneGridStyle
---@field hovered_region? { background?: string, border?: iced.Border }
---@field picked_split? { color?: string, width?: number }
---@field hovered_split? { color?: string, width?: number }

---@class iced.TableColumn
---@field header string|number|iced.Element
---@field width? string|number|{ fill_portion: integer }
---@field align_x? "left"|"center"|"right"
---@field align_y? "top"|"center"|"bottom"

---@class iced.CanvasRect
---@field type "rect"
---@field x? number
---@field y? number
---@field width number
---@field height number
---@field color string
---@field border? iced.Border

---@class iced.CanvasCircle
---@field type "circle"
---@field x? number
---@field y? number
---@field radius number
---@field color string
---@field border? iced.Border

---@class iced.CanvasLine
---@field type "line"
---@field from { x: number, y: number }
---@field to { x: number, y: number }
---@field color string
---@field width? number

---@class iced.CanvasPath
---@field type "path"
---@field points { x: number, y: number }[]
---@field color string
---@field width? number
---@field fill? boolean

---@class iced.CanvasText
---@field type "text"
---@field x? number
---@field y? number
---@field content string
---@field size? number
---@field color string

---@alias iced.CanvasShape iced.CanvasRect|iced.CanvasCircle|iced.CanvasLine|iced.CanvasPath|iced.CanvasText

---@class iced.ShaderProps: iced.Props
---@field source? string Inline WGSL fragment shader defining `fs_main`
---@field path? string WGSL file resolved against the profile directory; mutually exclusive with `source`
---@field textures? string[] Up to two raster paths bound as `riced_texture0`/`riced_texture1`
---@field extraArgs? table<string, number> Named f32 uniforms exposed as `riced.<name>`; tween with `transition.change`
---@field animated? boolean Request redraws so `riced.time` advances
---@field fps? integer Redraw cap for animated shaders, 1..240 (default 60)

---@class iced.Task
---@field type "focus"|"scroll_to"|"clipboard_read"|"clipboard_write"|"font"|"window"|"lock"|"unlock"|"exit"
---@field id? string
---@field x? number
---@field y? number
---@field content? string
---@field path? string
---@field action? "resize"|"move"|"close"|"fullscreen"|"windowed"
---@field window? any
---@field width? number
---@field height? number

---@class iced.Props
---@field width? string|number|{ fill_portion: integer }
---@field height? string|number|{ fill_portion: integer }
---@field padding? number|iced.Padding
---@field spacing? number
---@field size? number
---@field color? string
---@field on_press? any
---@field content_fit? "contain"|"cover"|"fill"|"none"|"scale_down"
---@field transition? iced.Transition
---@field variant? string Selected named stylesheet variant; prefer iced.variant(name, overrides)
---@field line_height? number|{ pixels: number }
---@field wrap? boolean|"none"|"word"|"glyph"|"word_or_glyph"
---@field align_x? "left"|"center"|"right"|"justified"
---@field align_y? "top"|"center"|"bottom"
---@field shaping? "auto"|"basic"|"advanced"
---@field center? boolean
---@field clip? boolean
---@field max_width? number
---@field max_height? number
---@field direction? "horizontal"|"vertical"|"both"
---@field scrollbar_hidden? boolean Hide scrollbars with zero width; wheel/touch scrolling stays enabled.
---@field auto_scroll? boolean
---@field thickness? number
---@field value? number|boolean|string
---@field girth? number
---@field vertical? boolean
---@field opacity? number
---@field font? string|iced.Font
---@field text_size? number
---@field label? string
---@field min? number
---@field max? number
---@field step? number
---@field options? string[]
---@field selected? string|number
---@field placeholder? string
---@field secure? boolean
---@field id? string
---@field scale? number
---@field x? number
---@field y? number
---@field tooltip? string
---@field position? "top"|"bottom"|"left"|"right"|"follow_cursor"
---@field gap? number
---@field columns? number
---@field fluid? number
---@field style? iced.Style|iced.RuleStyle|iced.ProgressStyle|iced.QrStyle|iced.MarkdownStyle|iced.PaneGridStyle
---@field cell_size? number
---@field total_size? number
---@field on_input? string
---@field on_submit? string
---@field on_paste? string
---@field on_toggle? string
---@field on_select? string
---@field on_change? string
---@field on_release? string
---@field on_scroll? string
---@field on_show? string
---@field on_hide? any
---@field on_resize? string
---@field on_enter? any
---@field on_exit? any
---@field on_press_delay? number Milliseconds a press waits before it reaches update; needs an id.
---@field on_move? string
---@field on_double_click? any
---@field on_right_press? any
---@field on_right_release? any
---@field on_middle_press? any
---@field on_middle_release? any
---@field on_action? string
---@field on_click? string
---@field on_drag? string
---@field on_link_click? string
---@field wrapping? boolean|"none"|"word"|"glyph"|"word_or_glyph"
---@field columns? iced.TableColumn[]
---@field key? string
---@field render? fun(item: any, index: integer): iced.Element
---@field min_size? number

---@class iced.LayerSettings
---@field id? string
---@field size? { width: string|integer, height: string|integer }
---@field layer? "background"|"bottom"|"top"|"overlay"
---@field anchor? ("top"|"bottom"|"left"|"right")[]
---@field exclusive_zone? integer
---@field margin? integer[]
---@field keyboard_interactivity? "none"|"on_demand"|"exclusive"
---@field output_option? "active"|"last_output"|string|integer
---@field events_transparent? boolean
---@field namespace? string
---@field blur_option? "none"|"full"|{ x: integer, y: integer, width: integer, height: integer }[]

---@class iced.WindowSettings
---@field id? string
---@field title? string
---@field width? integer
---@field height? integer
---@field client_side_decorations? boolean
---@field content iced.Element

---@class iced.PopupSettings
---@field id? string
---@field visible? boolean
---@field parent? string Defaults to the containing layer for nested popups
---@field width integer
---@field height integer
---@field x? number
---@field y? number
---@field anchor? string|{ x: number, y: number, width: number, height: number }
---@field anchor_edge? "none"|"top"|"bottom"|"left"|"right"|"top_left"|"top_right"|"bottom_left"|"bottom_right"
---@field gravity? "none"|"top"|"bottom"|"left"|"right"|"top_left"|"top_right"|"bottom_left"|"bottom_right"
---@field constraint_adjustment? "none"|"all"|"flip_x"|"flip_y"|"slide_x"|"slide_y"|"resize_x"|"resize_y"|("none"|"all"|"flip_x"|"flip_y"|"slide_x"|"slide_y"|"resize_x"|"resize_y")[]
---@field on_closed? fun()

---@class iced.LayerValues
---@field background "background"
---@field bottom "bottom"
---@field top "top"
---@field overlay "overlay"

---@class iced.ExtentValues
---@field fill "fill"

---@class iced.LengthValues
---@field fill "fill"
---@field shrink "shrink"
---@field fill_portion fun(portion: integer): { fill_portion: integer }

---@class iced.KeyboardInteractivityValues
---@field none "none"
---@field on_demand "on_demand"
---@field exclusive "exclusive"

---@class iced.OutputValues
---@field active "active"
---@field last_output "last_output"

---@class iced.BlurValues
---@field none "none"
---@field full "full"

---@class iced.PopupAnchorValues
---@field none "none"
---@field top "top"
---@field bottom "bottom"
---@field left "left"
---@field right "right"
---@field top_left "top_left"
---@field top_right "top_right"
---@field bottom_left "bottom_left"
---@field bottom_right "bottom_right"

---@class iced.PopupGravityValues
---@field none "none"
---@field top "top"
---@field bottom "bottom"
---@field left "left"
---@field right "right"
---@field top_left "top_left"
---@field top_right "top_right"
---@field bottom_left "bottom_left"
---@field bottom_right "bottom_right"

---@class iced.PopupConstraintAdjustmentValues
---@field none "none"
---@field all "all"
---@field flip_x "flip_x"
---@field flip_y "flip_y"
---@field slide_x "slide_x"
---@field slide_y "slide_y"
---@field resize_x "resize_x"
---@field resize_y "resize_y"

-- Elements and value helpers.

iced = {}

---Theme directory name used by every icon_path lookup; defaults to hicolor.
---@type string
iced.icon_theme = "hicolor"

---@return string[] themes Sorted, unique installed theme directory names.
function iced.icon_themes() end

---@param name string Icon name or absolute filename.
---@param options? { size?: integer, scale?: integer, path?: string, thumbnail?: boolean } Size defaults to 24, scale to 1; path is an application's extra icon directory; thumbnail caches a downscaled raster copy.
---@return string|nil path
function iced.icon_path(name, options) end

---@return string[] families Sorted, unique families in the renderer's font database.
function iced.fonts() end

---@type iced.LayerValues
iced.Layer = {
	background = "background",
	bottom = "bottom",
	top = "top",
	overlay = "overlay",
}

---@type iced.ExtentValues
iced.Extent = { fill = "fill" }

---@param portion integer
---@return { fill_portion: integer }
local function fill_portion(portion)
	return { fill_portion = portion }
end

---@type iced.LengthValues
iced.Length = {
	fill = "fill",
	shrink = "shrink",
	fill_portion = fill_portion,
}

---@type iced.KeyboardInteractivityValues
iced.KeyboardInteractivity = {
	none = "none",
	on_demand = "on_demand",
	exclusive = "exclusive",
}

---@type iced.OutputValues
iced.Output = { active = "active", last_output = "last_output" }

---@type iced.BlurValues
iced.Blur = { none = "none", full = "full" }

---@type iced.PopupAnchorValues
iced.PopupAnchor = {
	none = "none",
	top = "top",
	bottom = "bottom",
	left = "left",
	right = "right",
	top_left = "top_left",
	top_right = "top_right",
	bottom_left = "bottom_left",
	bottom_right = "bottom_right",
}

---@type iced.PopupGravityValues
iced.PopupGravity = {
	none = "none",
	top = "top",
	bottom = "bottom",
	left = "left",
	right = "right",
	top_left = "top_left",
	top_right = "top_right",
	bottom_left = "bottom_left",
	bottom_right = "bottom_right",
}

---@type iced.PopupConstraintAdjustmentValues
iced.PopupConstraintAdjustment = {
	none = "none",
	all = "all",
	flip_x = "flip_x",
	flip_y = "flip_y",
	slide_x = "slide_x",
	slide_y = "slide_y",
	resize_x = "resize_x",
	resize_y = "resize_y",
}

---@param width string|integer
---@param height string|integer
---@return { width: string|integer, height: string|integer }
function iced.Size(width, height) end

---@param color string
---@param percent number
---@return string
function iced.opacity(color, percent) end

---Sets default props for a built-in widget constructor and returns a copy of the current defaults.
---@param constructor function An iced widget constructor, such as iced.button
---@param props? iced.Props Defaults merged under explicit props; pass {} to clear
---@return iced.Props|nil
function iced.overrides(constructor, props) end

---Applies widget defaults for several kinds at once and returns the stylesheet.
---A widget entry with a `default` key is a variant map; without one it is the
---flat props form and clears that widget's variants.
---@param styles table<string|function, iced.Props|table<string, iced.Props>>
---@return table
function iced.stylesheet(styles) end

---Selects a named variant from the current stylesheet; `overrides` win over both
---the variant and its `default`.
---@param name string Variant name defined in iced.stylesheet
---@param overrides? iced.Props
---@return iced.Props
function iced.variant(name, overrides) end

---@param content string|number
---@param props? iced.Props
---@return iced.Element
function iced.text(content, props) end

---@param content string Single Lucide glyph char (resolve names via riced.plugins("lucide").resolve(name))
---@param props? iced.Props
---@return iced.Element
function iced.icon(content, props) end

---@param content iced.Element[]
---@param props? iced.Props
---@return iced.Element
function iced.row(content, props) end

---@param content iced.Element[]
---@param props? iced.Props
---@return iced.Element
function iced.column(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.container(content, props) end

---@param content string|number|iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.button(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.space(content, props) end

---@param content string
---@param props? iced.Props
---@return iced.Element
function iced.image(content, props) end

---@param content string
---@param props? iced.Props
---@return iced.Element
function iced.svg(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.rule(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.progress_bar(content, props) end

---@param content string
---@param props? iced.Props
---@return iced.Element
function iced.qr_code(content, props) end

---@param content iced.Element[]
---@param props? iced.Props
---@return iced.Element
function iced.stack(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.float(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.pin(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.tooltip(content, props) end

---@param content iced.Element[]
---@param props? iced.Props
---@return iced.Element
function iced.grid(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.checkbox(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.radio(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.toggler(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.slider(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.vertical_slider(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.mouse_area(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.sensor(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.scrollable(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.text_input(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.pick_list(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.text_editor(content, props) end

---@param content nil
---@param props? iced.Props
---@return iced.Element
function iced.combo_box(content, props) end

---@param content (string|number|iced.Element)[][]
---@param props? iced.Props
---@return iced.Element
function iced.table(content, props) end

---@param content any[]
---@param props? iced.Props
---@return iced.Element
function iced.list_view(content, props) end

---@param content string
---@param props? iced.Props
---@return iced.Element
function iced.markdown(content, props) end

---@param content fun(size: { width: number, height: number }): iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.responsive(content, props) end

---@param content iced.CanvasShape[]
---@param props? iced.Props
---@return iced.Element
function iced.canvas(content, props) end

---@param props iced.ShaderProps
---@return iced.Element
function iced.shader(props) end

---@param content iced.Element[]
---@param props? iced.Props
---@return iced.Element
function iced.pane_grid(content, props) end

---@param content iced.Element
---@param props? iced.Props
---@return iced.Element
function iced.region(content, props) end

---@param content iced.Element
---@param props { id: string }
---@return iced.Element
function iced.measure(content, props) end

---@param id string
---@return { x: number, y: number, width: number, height: number }|nil
function iced.bounds(id) end

---@param content iced.Element
---@param settings? iced.LayerSettings
---@return iced.Element
function iced.layer(content, settings) end

---@param settings iced.WindowSettings
---@return iced.Element
function iced.window(settings) end

---@param content iced.Element
---@param settings iced.PopupSettings
---@return iced.Element
function iced.popup(content, settings) end

---@param name string
---@param factory fun(): any Returns a widget prototype (view/render method) or a non-nil named value.
function iced.define(name, factory) end

---Returns a fresh event table, merging overrides and expanding shared timing.
---@param preset string|iced.TransitionPreset
---@param overrides? iced.TransitionPreset
---@return iced.Transition
function iced.transition(preset, overrides) end

---@param id string
---@param module string
---@param props? table<string, any>
---@return iced.Element
function iced.component(id, module, props) end

---@class iced.Subscription

---@param milliseconds integer
---@return iced.Subscription
function iced.every(milliseconds) end

---@return iced.Subscription
function iced.frames() end

---@param pressed? boolean
---@return iced.Subscription
function iced.on_key(pressed) end

---@return iced.Subscription
function iced.on_mouse() end

-- Daemon builder and extension proxies.

riced = {}

---@type table<string|function, iced.Props>|nil Applied before the first render; see iced.stylesheet.
riced.stylesheet = nil

---@class riced.FileOptions
---@field path string
---@field type? "json"|"toml"
---@field onLoaded? fun(file: riced.File, data: any)
---@field onError? fun(file: riced.File, error: string)

---Synced on the daemon's poll: external changes re-read `data` and re-run
---`onLoaded`; a change that fails to parse keeps the last good data, reports
---`onError`, and refuses `save` until `write` replaces the data.
---@class riced.File
---@field path string
---@field type "json"|"toml"
---@field data any
---@field error string?
---@field write fun(self: riced.File, data?: any): boolean, string?
---@field save fun(self: riced.File): boolean, string?

---@param options riced.FileOptions
---@return riced.File
function riced.file(options) end

---@class riced.LayerSettings
---@field start_mode? "background"|"active"|"all_screens"
---@field keyboard_interactivity? "none"|"on_demand"|"exclusive"

---@class riced.Settings
---@field id? string
---@field layer_settings? riced.LayerSettings

---@class riced.ShellInfo
---@field window any
---@field shell "layer"|"popup"|"window"|"input_panel"|"session_lock"

---@class riced.Daemon
---@field app table
---@field namespace string
local Daemon = {}

---@param app table
---@param namespace string
---@param update fun(self: table, event: any, component: string?): nil|iced.Task|iced.Task[]
---@param view fun(self: table, props: { window: any, width: number?, height: number?, shell: "layer"|"popup"|"window"|"input_panel"|"session_lock"? }): iced.Element|iced.Element[]|nil
---@return riced.Daemon
function riced.daemon(app, namespace, update, view) end

---@param value string|fun(window: any): string?
---@return riced.Daemon
function Daemon:title(value) end

---@param value fun(active: boolean): iced.Subscription|iced.Subscription[]|nil
---@return riced.Daemon
function Daemon:subscription(value) end

---@param value riced.Theme|fun(window: any): riced.Theme?
---@return riced.Daemon
function Daemon:theme(value) end

---@param value fun(palette: riced.Theme): { background_color?: string, text_color?: string }|nil
---@return riced.Daemon
function Daemon:style(value) end

---@param value fun(event: any): any
---@return riced.Daemon
function Daemon:redraw_scope(value) end

---@param value riced.Settings
---@return riced.Daemon
function Daemon:settings(value) end

---@param value fun(self: table, info: riced.ShellInfo): any?
---@return riced.Daemon
function Daemon:on_new_shell(value) end

---@return riced.Daemon
function Daemon:run() end

---@param handlers table<string, fun(self: table, args: string[])>
function riced.ipc(handlers) end

---Watches a file and calls the callback with its contents, or nil when the
---file is missing or not valid UTF-8. Paths may be absolute, `~/`-prefixed, or
---profile-relative. The first observation only records the initial stamp.
---@param path string
---@param callback? fun(self: table, contents: string?)
function riced.watch(path, callback) end

---@class riced.Extension
---@field name string
---@field alive boolean
---@field store table<string, any>
---@field state string[]

---@param name string
---@return riced.Extension
function riced.plugins(name) end

---@param name string
---@return riced.Extension
function riced.plugin(name) end

---@param name string
---@return riced.Extension
function iced.plugin(name) end

---@param name string
---@return riced.Extension
function iced.plugins(name) end
