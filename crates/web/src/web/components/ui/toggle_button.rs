use topcoat::{
    Result,
    context::Cx,
    view::{Attributes, Child, StaticClass, View, class, component, view},
};

const TOGGLE_BUTTON: StaticClass = class!(
    "group inline-flex h-8 cursor-pointer items-center gap-2 rounded-sm border border-border \
     bg-white/5 px-3 font-mono text-xs font-semibold tracking-[0.12em] text-muted-foreground \
     uppercase shadow-xs transition-colors outline-none hover:border-signal/50 \
     hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 \
     focus-visible:ring-offset-background disabled:pointer-events-none disabled:opacity-50 \
     data-[checked=true]:border-signal/50 data-[checked=true]:bg-signal/10 \
     data-[checked=true]:text-signal",
);

const TOGGLE_DOT: StaticClass = class!(
    "hud-dot bg-white/30 text-white/30 group-data-[checked=true]:bg-signal \
     group-data-[checked=true]:text-signal",
);

/// A HUD-styled switch button with a status indicator dot.
#[component]
pub async fn toggle_button(
    cx: &Cx,
    #[default] checked: Option<bool>,
    #[default] mut attrs: Attributes,
    #[default] child: Child<'_>,
) -> Result<impl View> {
    let checked_attr = checked.map(|is_checked| if is_checked { "true" } else { "false" });
    Ok(view! {
        <button
            type="button"
            role="switch"
            aria-checked=(checked_attr)
            data-checked=(checked_attr)
            class=(class!(TOGGLE_BUTTON, attrs.remove("class")))
            (attrs)
        >
            <span class=(TOGGLE_DOT)></span>
            <span>(child)</span>
        </button>
    })
}
