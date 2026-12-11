use crate::web::components::platform_style::{
    platform_icon, platform_style, source_to_platform_kind,
};
use rtmp_core::chat::Source;
use topcoat::context::Cx;
use topcoat::{
    Result,
    view::{View, component, view},
};

pub(crate) fn source_color(source: Source) -> &'static str {
    platform_style(source_to_platform_kind(source)).text_color
}

#[component]
pub(crate) async fn chat_source_icon(cx: &Cx, source: Source) -> Result<impl View> {
    let kind = source_to_platform_kind(source);
    let style = platform_style(kind);

    Ok(view! {
        <span
            class=(format!("mt-0.5 shrink-0 {}", style.text_color))
            title=(source.to_string())
        >
            platform_icon(kind: kind, size: 18)
        </span>
    })
}
