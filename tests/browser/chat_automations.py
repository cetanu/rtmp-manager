"""Exercise generic Rhai automations below chat, including real stream live gating."""

import argparse
from base64 import b64decode
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory
import time

from chat_layout import dashboard
from playwright.sync_api import expect, sync_playwright


def wait_status(context, base_url, allowed):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        state = context.request.get(base_url + "/api/stream/status").json()["state"]
        if state in allowed:
            return state
        time.sleep(0.1)
    raise AssertionError(f"Stream status was {state}, expected {allowed}")


def check_script_editor(editor):
    draft = editor.get_by_role("textbox", name="Rhai script", exact=True)
    source = editor.locator("[data-handler-script]")
    trigger = editor.get_by_label("Handler trigger", exact=True)
    vim_toggle = editor.get_by_role("checkbox", name="Vim mode")
    expect(vim_toggle).to_be_visible()
    expect(draft).to_contain_text("when the message matches")
    trigger.select_option("webhook")
    expect(draft).to_contain_text("when the JMESPath expression")

    draft.fill("let points = 12;")
    expect(source).to_have_value("let points = 12;")
    keyword = draft.get_by_text("let", exact=True)
    expect(keyword).to_have_css("color", "rgb(207, 171, 255)")
    trigger.select_option("chat")
    expect(source).to_have_value("let points = 12;")

    vim_toggle.check()
    draft.press("0")
    draft.press("i")
    draft.press("x")
    draft.press("Escape")
    expect(source).to_have_value("xlet points = 12;")
    draft.press("u")
    expect(source).to_have_value("let points = 12;")
    vim_toggle.uncheck()

    draft.fill('let points = 12; "Draft points: " + points.to_string()')
    editor.get_by_label("Message pattern", exact=True).fill("^sample$")
    editor.get_by_placeholder("Type a sample chat message").fill("sample")
    editor.get_by_role("button", name="Send test message").click()
    expect(editor.get_by_role("status")).to_contain_text("Output: Draft points: 12")


def check_media_picker(page, panel, editor):
    overlay = panel.get_by_role("link", name="OBS Overlay")
    expect(overlay).to_have_attribute("href", "/overlay/alerts?key=browser-test-overlay-token")
    draft = editor.get_by_role("textbox", name="Rhai script", exact=True)
    source = editor.locator("[data-handler-script]")
    editor.get_by_label("Handler name", exact=True).fill("Media draft")
    draft.fill("let before = 1;\nlet after = 2;")
    draft.press("ArrowUp")
    draft.press("ArrowDown")
    draft.press("Home")
    editor.get_by_role("button", name="Insert media", exact=True).click()
    picker = page.get_by_role("dialog", name="Insert media", exact=True)
    expect(picker.get_by_text("No files yet", exact=True)).to_be_visible()
    expect(picker.get_by_role("link", name="OBS Overlay")).to_be_hidden()
    picker.get_by_label("Upload alert media", exact=True).set_input_files({
        "name": "cheer.gif",
        "mimeType": "image/gif",
        "buffer": b64decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"),
    })
    expect(picker.get_by_role("button", name="Insert into script")).to_be_visible()
    picker.get_by_role("button", name="Insert into script").click()
    expect(draft).to_be_focused()
    expect(source).to_have_value(
        'let before = 1;\noverlay.show(#{ image: "cheer.gif", '
        'position: #{x: 0, y: 0, width: 26, height: 30}, duration_ms: 8000 });\n'
        'let after = 2;'
    )
    draft.press("ControlOrMeta+z")
    expect(source).to_have_value("let before = 1;\nlet after = 2;")
    expect(editor.get_by_label("Handler name", exact=True)).to_have_value("Media draft")
    panel.get_by_role("button", name="Media library", exact=True).click()
    library = page.get_by_role("dialog", name="Media library", exact=True)
    expect(library.get_by_role("region", name="Media", exact=True)).to_contain_text(
        "cheer.gif"
    )
    expect(library.get_by_role("link", name="OBS Overlay")).to_have_count(0)
    expect(library.get_by_role("button", name="Delete cheer.gif")).to_be_visible()
    expect(library.get_by_role("button", name="Select cheer.gif")).to_be_hidden()
    upload = library.get_by_text("Upload", exact=True)
    upload_input = library.get_by_label("Upload alert media", exact=True)
    hint = library.get_by_role("tooltip", include_hidden=True)
    expect(hint).to_be_hidden()
    upload.hover()
    expect(hint).to_be_in_viewport(ratio=1)
    library.get_by_role("heading", name="Media library", exact=True).hover()
    expect(hint).to_be_hidden()
    page.keyboard.press("Tab")
    page.keyboard.press("Tab")
    expect(upload_input).to_be_focused()
    expect(hint).to_be_visible()

    with TemporaryDirectory() as directory:
        clip = Path(directory) / "thumbnail.mp4"
        subprocess.run(
            [
                "ffmpeg", "-v", "error", "-f", "lavfi", "-i", "color=red:s=32x32:d=1",
                "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip),
            ],
            check=True,
            capture_output=True,
        )
        upload_input.set_input_files({
            "name": clip.name,
            "mimeType": "video/mp4",
            "buffer": clip.read_bytes(),
        })

    video = library.locator('video[aria-label="Preview thumbnail.mp4"]')
    expect(video).to_have_js_property("videoWidth", 32)
    page.wait_for_function("""() => {
        const video = document.querySelector('video[aria-label="Preview thumbnail.mp4"]');
        return video?.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA && video.paused;
    }""")
    library.get_by_role("button", name="Close", exact=True).click()


def check_automations(browser, base_url, viewport):
    context = browser.new_context(viewport=viewport)
    context.route("https://fonts.googleapis.com/**", lambda route: route.abort())
    context.route("https://fonts.gstatic.com/**", lambda route: route.abort())
    page = context.new_page()
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    stream = None
    try:
        page.goto(base_url + "/preview")
        page.evaluate("window.testNavigationMarker = true")
        nav = page.get_by_role("navigation", name="Primary navigation")
        panel = page.locator("#chat-automations")
        library = page.get_by_role("dialog", name="Media library", exact=True)
        # The library must bind on first navigation to Events and after returning.
        for _ in range(2):
            nav.get_by_role("link", name="Events", exact=True).click()
            panel.get_by_role("button", name="Media library", exact=True).click()
            expect(library).to_be_visible()
            assert page.evaluate("window.testNavigationMarker")
            page.keyboard.press("Escape")
            expect(library).to_be_hidden()
            nav.get_by_role("link", name="Preview", exact=True).click()
            expect(panel).to_have_count(0)
        nav.get_by_role("link", name="Events", exact=True).click()
        reference = page.locator("#scripting-reference")
        reference_body = page.locator("#scripting-reference-body")
        # Automations sit on Events with the Variables and Memory buttons inside;
        # execution log and webhook audit live on Logs.
        expect(panel.get_by_role("button", name="Variables", exact=True)).to_be_visible()
        expect(panel.get_by_role("button", name="Memory", exact=True)).to_be_visible()
        panel.get_by_role("button", name="Variables", exact=True).click()
        variables = page.get_by_role("region", name="Variables", exact=True)
        expect(variables).to_contain_text("No variables configured.")
        variables.get_by_role("textbox", name="New variable key").fill("greeting")
        variables.get_by_role("textbox", name="New variable value").fill("Hello")
        variables.get_by_role("button", name="Add", exact=True).click()
        row = variables.locator('[data-variable-row="greeting"]')
        expect(row.get_by_role("textbox", name="Variable value")).to_have_value("Hello")
        expect(variables.get_by_role("heading", name="Add variable (1/", exact=False)).to_be_visible()
        variables.get_by_role("button", name="Close", exact=True).click()
        expect(variables).not_to_be_visible()
        panel.get_by_role("button", name="Memory", exact=True).click()
        memory_panel = page.get_by_role("region", name="Memory", exact=True)
        expect(memory_panel).to_be_visible()
        expect(memory_panel).to_contain_text("No persistent state stored yet.")
        memory_panel.get_by_role("button", name="Close", exact=True).click()
        expect(memory_panel).not_to_be_visible()
        expect(reference).to_be_visible()
        expect(reference_body).to_be_visible()
        panel_box = panel.bounding_box()
        ref_box = reference.bounding_box()
        if viewport["width"] >= 1024:
            # Split side-by-side in two roughly equal halves on wide screens.
            assert panel_box["x"] + panel_box["width"] <= ref_box["x"] + 1
            assert abs(panel_box["width"] - ref_box["width"]) < 4
            expect(reference.get_by_role("button", name="Collapse", exact=True)).to_be_hidden()
        else:
            # Stacked and collapsible on small screens, expanded by default.
            assert panel_box["y"] + panel_box["height"] <= ref_box["y"] + 1
            toggle_ref = reference.get_by_role("button", name="Collapse", exact=True)
            expect(toggle_ref).to_be_visible()
            expect(toggle_ref).to_have_attribute("aria-expanded", "true")
            toggle_ref.click()
            expect(reference_body).to_be_hidden()
            expand_ref = reference.get_by_role("button", name="Expand", exact=True)
            expect(expand_ref).to_have_attribute("aria-expanded", "false")
            expand_ref.click()
            expect(reference_body).to_be_visible()
        expect(page.locator("#webhook-audit")).to_have_count(0)
        expect(panel.locator("[data-automation-log]")).to_have_count(0)
        logs_page = context.new_page()
        logs_page.on("pageerror", lambda error: errors.append(str(error)))
        logs_page.goto(base_url + "/logs")
        expect(logs_page.get_by_role("tab", name="SYSTEM LOG", exact=True)).to_have_attribute(
            "aria-selected", "true"
        )
        logs_page.get_by_role("tab", name="WEBHOOK LOGS", exact=True).click()
        expect(logs_page.locator("#webhook-audit")).to_be_visible()
        logs_page.get_by_role("tab", name="HANDLERS LOG", exact=True).click()
        automation_log = logs_page.locator("[data-automation-log]")
        expect(automation_log).to_be_visible()
        panel.get_by_role("button", name="New handler", exact=True).click()
        editor = page.get_by_role("region", name="New handler", exact=True)
        expect(editor).to_be_visible()
        expect(panel.get_by_role("button", name="New handler", exact=True)).to_have_attribute(
            "aria-expanded", "true"
        )
        assert editor.bounding_box()["y"] < panel.get_by_role("table").bounding_box()["y"]
        if viewport["width"] >= 1024:
            expect(reference.get_by_role("heading", name="Scripting reference")).to_be_in_viewport()
        else:
            editor.get_by_role("link", name="Scripting reference").click()
            expect(reference.get_by_role("heading", name="Scripting reference")).to_be_in_viewport()
            reference.get_by_role("link", name="Back to editor").click()
            expect(editor.get_by_label("Handler name", exact=True)).to_be_in_viewport()
        check_script_editor(editor)
        check_media_picker(page, panel, editor)
        editor.get_by_role("button", name="Cancel", exact=True).click()
        expect(editor).not_to_be_visible()
        panel.get_by_role("button", name="New handler", exact=True).click()
        editor.get_by_label("Handler name", exact=True).fill("Points")
        editor.get_by_role("textbox", name="Rhai script", exact=True).fill(
            'let points = if viewer.contains("points") { viewer.points } else { 0 }; '
            "viewer.points = points + 1; "
            'message.author + " has " + viewer.points.to_string() + " points"'
        )
        panel.get_by_label("Handler enabled", exact=True).check()
        panel.get_by_label("Message pattern", exact=True).fill("[")
        panel.get_by_role("button", name="Save", exact=True).click()
        expect(editor.get_by_role("alert")).to_contain_text(
            re.compile("pattern", re.IGNORECASE)
        )
        expect(editor).to_be_visible()
        panel.get_by_label("Message pattern", exact=True).fill("(?i)^!point [0-9]+$")
        panel.get_by_role("button", name="Save", exact=True).click()
        expect(editor).not_to_be_visible()
        row = panel.locator("[data-automation-id]").first
        expect(
            row.get_by_role("img", name="Enabled · no active stream", exact=True)
        ).to_be_visible()
        expect(row.get_by_role("button", name="Delete", exact=True)).to_be_visible()
        expect(row.get_by_text("(?i)^!point [0-9]+$", exact=True)).to_be_visible()
        dot = row.get_by_role("img")
        name_cell = row.get_by_text("Points", exact=True)
        assert dot.bounding_box()["x"] < name_cell.bounding_box()["x"]
        expect(dot).to_have_class(re.compile("bg-warn"))

        message_number = 0

        def send(text="!point"):
            nonlocal message_number
            message_number += 1
            # Distinct text keeps spam filtering from suppressing repeated test commands.
            response = context.request.post(
                base_url + "/api/chat/test",
                data={
                    "source": "twitch",
                    "author": "test_viewer",
                    "user_id": "viewer-123",
                    "text": f"{text.strip()} {message_number}",
                },
            )
            assert response.ok, response.text()
            return response.json()

        send()
        expect(automation_log).to_contain_text("No executions yet")
        config = context.request.get(base_url + "/api/config").json()
        target = f"rtmp://{config['server']['listen']}/live/local-ingest"
        stream = subprocess.Popen(
            [
                "ffmpeg",
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x180:r=10",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "20",
                "-c:a",
                "aac",
                "-f",
                "flv",
                target,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_status(context, base_url, {"preparing", "preview_ready", "preview_failed"})
        send()
        expect(automation_log).to_contain_text("No executions yet")
        preview = context.new_page()
        preview.goto(base_url + "/preview")
        preview.get_by_role("button", name="PUBLISH", exact=True).click()
        wait_status(context, base_url, {"live"})
        expect(
            row.get_by_role("img", name="Enabled · live", exact=True)
        ).to_be_visible()
        expect(dot).to_have_class(re.compile("bg-signal"))
        send(" !POINT ")
        expect(automation_log).to_contain_text("test_viewer has 1 points")
        send()
        expect(automation_log).to_contain_text("test_viewer has 2 points")
        # Execution updates must preserve an open editor and its draft.
        edit = row.get_by_role("button", name="Edit", exact=True)
        # Put the row below the fold so inserting the editor can trigger scroll anchoring.
        scroll_spacing = page.add_style_tag(content="""
            #chat-automations table { margin-top: 200vh; }
            body { padding-bottom: 100vh; }
        """)
        scroll_y = edit.evaluate("""button => {
            button.scrollIntoView({ block: 'center' });
            return window.scrollY;
        }""")
        edit.click()
        editor = page.get_by_role("region", name="Edit handler", exact=True)
        expect(editor).to_be_visible()
        page.evaluate("""() => new Promise(resolve => {
            requestAnimationFrame(() => requestAnimationFrame(resolve));
        })""")
        assert page.evaluate("scrollY") == scroll_y
        scroll_spacing.evaluate("(style) => style.remove()")
        editor.get_by_label("Handler name", exact=True).fill("Unsaved draft")
        send()
        expect(automation_log).to_contain_text("test_viewer has 3 points")
        expect(editor).to_be_visible()
        expect(editor.get_by_label("Handler name", exact=True)).to_have_value(
            "Unsaved draft"
        )
        bounds = editor.bounding_box()
        assert bounds["width"] <= viewport["width"]
        editor.get_by_role("button", name="Cancel", exact=True).click()
        toggle = row.get_by_role("switch", name="Toggle Enabled for Points", exact=True)
        expect(toggle).to_have_attribute("aria-checked", "true")
        toggle.click()
        expect(toggle).to_have_attribute("aria-checked", "false")
        expect(row.get_by_role("img", name="Disabled", exact=True)).to_be_visible()
        expect(dot).to_have_class(re.compile("bg-live"))
        send()
        expect(automation_log).not_to_contain_text("test_viewer has 4 points")
        # Editing retains stored data and does not re-enable a disabled automation.
        row.get_by_role("button", name="Edit", exact=True).click()
        editor = page.get_by_role("region", name="Edit handler", exact=True)
        expect(editor).to_be_visible()
        editor.get_by_role("textbox", name="Rhai script", exact=True).fill(
            "viewer.points += 10; viewer.points.to_string()"
        )
        editor.get_by_role("button", name="Save", exact=True).click()
        expect(editor).not_to_be_visible()
        expect(row.get_by_role("img", name="Disabled", exact=True)).to_be_visible()
        expect(dot).to_have_class(re.compile("bg-live"))
        toggle.click()
        expect(toggle).to_have_attribute("aria-checked", "true")
        send()
        expect(automation_log.get_by_text("13", exact=True)).to_be_visible()
        panel.get_by_role("button", name="Memory", exact=True).click()
        expect(memory_panel).to_be_visible()
        expect(memory_panel).to_contain_text("Points")
        expect(memory_panel).to_contain_text("twitch:viewer-123")
        expect(memory_panel).to_contain_text('"points": 13')
        memory_panel.get_by_role("button", name="Close", exact=True).click()
        expect(memory_panel).not_to_be_visible()
        page.reload()
        expect(panel).to_contain_text("Points")
        logs_page.reload()
        logs_page.get_by_role("tab", name="HANDLERS LOG", exact=True).click()
        expect(automation_log.get_by_text("13", exact=True)).to_be_visible()
        preview.get_by_role("button", name="LIVE", exact=True).click()
        wait_status(context, base_url, {"preparing", "preview_ready", "preview_failed"})
        expect(
            row.get_by_role("img", name="Enabled · no active stream", exact=True)
        ).to_be_visible()
        send()
        expect(automation_log.get_by_text("23", exact=True)).to_have_count(0)
        assert not errors, errors
        row.get_by_role("button", name="Delete", exact=True).click()
        expect(panel.locator("[data-automation-id]")).to_have_count(1)
        row.get_by_role("button", name="Confirm Delete", exact=True).click()
        expect(panel.locator("[data-automation-id]")).to_have_count(0)
        panel.get_by_role("button", name="Memory", exact=True).click()
        expect(memory_panel).to_be_visible()
        expect(memory_panel).to_contain_text("No persistent state stored yet.")
        memory_panel.get_by_role("button", name="Close", exact=True).click()
        expect(memory_panel).not_to_be_visible()
        assert not errors, errors
        print(f"PASS: chat automations at {viewport['width']}×{viewport['height']}")
    finally:
        if stream:
            stream.terminate()
            try:
                stream.wait(timeout=5)
            except subprocess.TimeoutExpired:
                stream.kill()
                stream.wait()
        context.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=("debug", "release"), default="debug")
    args = parser.parse_args()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(headless=True)
        try:
            for viewport in (
                {"width": 1440, "height": 900},
                {"width": 390, "height": 844},
            ):
                with dashboard(args.profile) as base_url:
                    check_automations(browser, base_url, viewport)
        finally:
            browser.close()


if __name__ == "__main__":
    main()
