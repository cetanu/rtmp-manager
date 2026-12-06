use super::icon::trash_icon;
use topcoat::{
    Result,
    context::Cx,
    runtime::{Event, signal},
    view::{Attributes, StaticClass, View, class, component, view},
};

const DELETE_BUTTON: StaticClass = class!(
    "inline-flex size-8 shrink-0 cursor-pointer items-center justify-center rounded-sm \
     border border-border text-muted-foreground transition-colors outline-none \
     hover:border-destructive hover:text-red-300 \
     focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 \
     focus-visible:ring-offset-background \
     disabled:pointer-events-none disabled:opacity-50 \
     data-[confirming=true]:border-destructive data-[confirming=true]:bg-destructive/20 \
     data-[confirming=true]:text-red-300",
);

/// A trash-icon delete button that requires a second click to confirm.
#[component]
pub async fn confirm_delete(
    cx: &Cx,
    #[default]
    #[into]
    label: String,
    #[default]
    #[into]
    title: String,
    #[default] mut attrs: Attributes,
) -> Result<impl View> {
    let confirming = signal(cx, || false);
    let label = if label.is_empty() {
        "Delete".to_owned()
    } else {
        label
    };
    let confirm_label = format!("Confirm {label}");
    let default_title = if title.is_empty() {
        "Delete".to_owned()
    } else {
        title
    };
    let aria_label_default = label.clone();
    let title_default = default_title.clone();
    Ok(view! {
        <button
            class=(class!(DELETE_BUTTON, attrs.remove("class")))
            aria-label=(label)
            :aria-label=$(if confirming.get() {
                confirm_label.clone()
            } else {
                aria_label_default.clone()
            })
            title=(default_title)
            :title=$(if confirming.get() {
                "Click again to confirm deletion".to_owned()
            } else {
                title_default.clone()
            })
            :data-confirming=$(confirming.get())
            @click=$(|event: Event| {
                if !confirming.get() {
                    event.prevent_default();
                    event.stop_propagation();
                    confirming.set(true);
                }
            })
            @blur=$(|_event: Event| confirming.set(false))
            @keydown=$(|event: Event| {
                if event.key == "Escape" {
                    confirming.set(false);
                }
            })
            aria-live="polite"
            (attrs)
        >
            trash_icon()
        </button>
    })
}
