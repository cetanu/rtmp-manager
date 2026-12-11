use rtmp_core::chat::Source;
use rtmp_core::config::TargetPlatformKind;
use topcoat::{
    Result,
    context::Cx,
    view::{View, component, view},
};

pub(crate) struct PlatformStyle {
    pub(crate) text_color: &'static str,
    pub(crate) icon_color: &'static str,
    pub(crate) badge_class: &'static str,
    pub(crate) action_button_class: &'static str,
}

const GENERIC_STYLE: PlatformStyle = PlatformStyle {
    text_color: "text-muted-foreground",
    icon_color: "text-muted-foreground",
    badge_class: "border-border bg-white/5 text-muted-foreground",
    action_button_class: "border-white/10 bg-white/5 text-foreground hover:border-white/25 hover:bg-white/10",
};

const TWITCH_STYLE: PlatformStyle = PlatformStyle {
    text_color: "text-[#9146ff]",
    icon_color: "text-[#a970ff]",
    badge_class: "border-[#9146ff]/50 bg-[#9146ff]/15 text-[#c49bff]",
    action_button_class: "border-[#9146ff]/45 bg-[#9146ff]/15 text-[#c49bff] hover:border-[#9146ff] hover:bg-[#9146ff]/25 hover:text-[#e3d1ff]",
};

const YOUTUBE_STYLE: PlatformStyle = PlatformStyle {
    text_color: "text-[#ff0033]",
    icon_color: "text-[#ff0033]",
    badge_class: "border-[#ff0033]/50 bg-[#ff0033]/15 text-[#ff6b81]",
    action_button_class: "border-[#ff0033]/45 bg-[#ff0033]/15 text-[#ff6b81] hover:border-[#ff0033] hover:bg-[#ff0033]/25 hover:text-[#ff99a8]",
};

const KICK_STYLE: PlatformStyle = PlatformStyle {
    text_color: "text-[#53fc18]",
    icon_color: "text-[#53fc18]",
    badge_class: "border-[#53fc18]/50 bg-[#53fc18]/15 text-[#53fc18]",
    action_button_class: "border-[#53fc18]/45 bg-[#53fc18]/15 text-[#53fc18] hover:border-[#53fc18] hover:bg-[#53fc18]/25 hover:text-[#8bff61]",
};

const X_STYLE: PlatformStyle = PlatformStyle {
    text_color: "text-zinc-100",
    icon_color: "text-white",
    badge_class: "border-white/25 bg-black text-white",
    action_button_class: "border-white/25 bg-black text-white hover:border-white/60 hover:bg-zinc-900 hover:text-white",
};

pub(crate) fn platform_style(kind: TargetPlatformKind) -> &'static PlatformStyle {
    match kind {
        TargetPlatformKind::Generic => &GENERIC_STYLE,
        TargetPlatformKind::Twitch => &TWITCH_STYLE,
        TargetPlatformKind::YouTube => &YOUTUBE_STYLE,
        TargetPlatformKind::Kick => &KICK_STYLE,
        TargetPlatformKind::X => &X_STYLE,
    }
}

pub(crate) fn platform_button_class(kind: TargetPlatformKind) -> String {
    format!(
        "inline-flex h-8 shrink-0 cursor-pointer items-center justify-center gap-2 rounded-sm border px-3 font-mono text-xs font-semibold tracking-[0.12em] uppercase whitespace-nowrap shadow-xs transition-colors outline-none select-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:pointer-events-none disabled:opacity-50 {}",
        platform_style(kind).action_button_class,
    )
}

pub(crate) fn source_to_platform_kind(source: Source) -> TargetPlatformKind {
    match source {
        Source::Twitch => TargetPlatformKind::Twitch,
        Source::YouTube => TargetPlatformKind::YouTube,
        Source::Kick => TargetPlatformKind::Kick,
        Source::X => TargetPlatformKind::X,
    }
}

#[component]
pub(crate) async fn platform_icon(
    cx: &Cx,
    kind: TargetPlatformKind,
    #[default] size: u16,
) -> Result<impl View> {
    let px = if size == 0 { 16 } else { size };
    let px_str = px.to_string();

    Ok(view! {
        <svg
            aria-hidden="true"
            width=(px_str.clone())
            height=(px_str)
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            class="shrink-0"
        >
            match kind {
                TargetPlatformKind::Twitch => {
                    <path d="M21 2H3v16h5v4l4-4h5l4-4V2Z" />
                    <path d="M11 11V7M16 11V7" />
                }
                TargetPlatformKind::YouTube => {
                    <path
                        d="M21.5 7.2a2.8 2.8 0 0 0-2-2C17.7 4.7 12 4.7 12 4.7s-5.7 0-7.5.5a2.8 2.8 0 0 0-2 2C2 9 2 12 2 12s0 3 .5 4.8a2.8 2.8 0 0 0 2 2c1.8.5 7.5.5 7.5.5s5.7 0 7.5-.5a2.8 2.8 0 0 0 2-2C22 15 22 12 22 12s0-3-.5-4.8Z"
                    />
                    <path d="m10 15 5-3-5-3v6Z" fill="currentColor" stroke="none" />
                }
                TargetPlatformKind::Kick => {
                    <path
                        d="M4 3h5v7.2L16.2 3H22l-8.5 9 8.5 9h-5.8L9 13.7V21H4V3Z"
                        fill="currentColor"
                        stroke="none"
                    />
                }
                TargetPlatformKind::X => {
                    <path
                        d="M21.742 21.75l-7.563-11.179 7.056-8.321h-2.456l-5.691 6.714-4.54-6.714H2.359l7.29 10.776L2.25 21.75h2.456l6.035-7.118 4.818 7.118h6.191-.008zM7.739 3.818L18.81 20.182h-2.447L5.29 3.818h2.447z"
                        fill="currentColor"
                        stroke="none"
                    />
                }
                TargetPlatformKind::Generic => {
                    <path d="M4.9 19.1C1 15.2 1 8.8 4.9 4.9" />
                    <path d="M7.8 16.2c-2.3-2.3-2.3-6.1 0-8.5" />
                    <circle cx="12" cy="12" r="2" fill="currentColor" stroke="none" />
                    <path d="M16.2 7.8c2.3 2.3 2.3 6.1 0 8.5" />
                    <path d="M19.1 4.9C23 8.8 23 15.1 19.1 19" />
                }
            }
        </svg>
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use topcoat::view::ViewExt;

    async fn render_icon(kind: TargetPlatformKind) -> String {
        let cx = Cx::default();
        let cx = &cx;
        let v = view! { platform_icon(kind: kind, size: 16) };
        v.single().await.expect("render platform_icon").render(cx)
    }

    #[tokio::test]
    async fn renders_unescaped_platform_svg_icons() {
        let twitch = render_icon(TargetPlatformKind::Twitch).await;
        assert!(twitch.contains("<svg"), "expected <svg> element: {twitch}");
        assert!(
            twitch.contains("M21 2H3v16h5v4l4-4h5l4-4V2Z"),
            "expected Twitch glitch path: {twitch}"
        );
        assert!(
            !twitch.contains("&lt;path"),
            "SVG paths must not be HTML-escaped: {twitch}"
        );

        let kick = render_icon(TargetPlatformKind::Kick).await;
        assert!(
            kick.contains("M4 3h5v7.2L16.2 3H22l-8.5 9 8.5 9h-5.8L9 13.7V21H4V3Z"),
            "expected Kick K path: {kick}"
        );

        let youtube = render_icon(TargetPlatformKind::YouTube).await;
        assert!(youtube.contains("m10 15 5-3-5-3v6Z"));

        let x = render_icon(TargetPlatformKind::X).await;
        assert!(x.contains("M21.742 21.75"));

        let generic = render_icon(TargetPlatformKind::Generic).await;
        assert!(generic.contains("<circle"));
    }
}
