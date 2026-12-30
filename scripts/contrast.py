#!/usr/bin/env python3
"""WCAG 2.2 contrast of the shared colour roles.

Reads Tailwind's palette and apps/base/ui/assets/css/app.css. Text roles must
be at least 4.5:1 on the surface, the canvas, the sidebar and a sunken row,
in light and dark and for every adopter accent's brand ink. The focus outline
must be at least 3:1 on white, the sidebar and a sunken row. A field edge
(`control-line`) must be at least 3:1 against the surface.

A page-level scanner is not run here. The unmounted platform CI job has no
database, session or mounted domain, so it cannot open Suppliers or any other
signed-in page. This check is what that job can prove.

Run after `npm ci --prefix apps/base/ui/assets`.
"""

import math
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
THEME = ROOT / "apps/base/ui/assets/node_modules/tailwindcss/theme.css"
APP = ROOT / "apps/base/ui/assets/css/app.css"

TEXT = ("ink-strong", "ink", "ink-muted", "ink-subtle", "ink-faint", "link", "muted", "danger-ink")
TEXT_MIN = 4.5
UI_MIN = 3.0
ACCENTS = ("teal", "cyan", "indigo", "violet", "fuchsia", "lime")


def fail(message):
    print(f"contrast: {message}", file=sys.stderr)
    sys.exit(1)


def lin_channel(channel):
    """Gamma-encoded sRGB channel (0–1) to linear light."""
    if channel <= 0.04045:
        return channel / 12.92
    return ((channel + 0.055) / 1.055) ** 2.4


def gamma_channel(channel):
    channel = min(1.0, max(0.0, channel))
    if channel <= 0.0031308:
        return 12.92 * channel
    return 1.055 * (channel ** (1 / 2.4)) - 0.055


def luminance(rgb):
    red, green, blue = rgb
    return 0.2126 * lin_channel(red) + 0.7152 * lin_channel(green) + 0.0722 * lin_channel(blue)


def contrast(foreground, background):
    lighter = max(luminance(foreground), luminance(background))
    darker = min(luminance(foreground), luminance(background))
    return (lighter + 0.05) / (darker + 0.05)


def oklch_to_srgb(lightness, chroma, hue):
    """OKLCH to gamma-encoded sRGB. CSS Color 4."""
    hue = math.radians(hue)
    a = chroma * math.cos(hue)
    b = chroma * math.sin(hue)
    long = lightness + 0.3963377774 * a + 0.2158037573 * b
    medium = lightness - 0.1055613458 * a - 0.0638541728 * b
    short = lightness - 0.0894841775 * a - 1.2914855480 * b
    long **= 3
    medium **= 3
    short **= 3
    red = 4.0767416621 * long - 3.3077115913 * medium + 0.2309699292 * short
    green = -1.2684380046 * long + 2.6097574011 * medium - 0.3413193965 * short
    blue = -0.0041960863 * long - 0.7034186147 * medium + 1.7076147010 * short
    return (gamma_channel(red), gamma_channel(green), gamma_channel(blue))


def parse_oklch(text):
    match = re.fullmatch(
        r"oklch\(\s*([0-9.]+)(%?)\s+([0-9.]+)\s+([0-9.]+)\s*\)",
        text.strip(),
    )
    if not match:
        return None
    lightness = float(match.group(1))
    if match.group(2) == "%":
        lightness /= 100
    return oklch_to_srgb(lightness, float(match.group(3)), float(match.group(4)))


def parse_hex(text):
    match = re.fullmatch(r"#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})", text.strip())
    if not match:
        return None
    digits = match.group(1)
    if len(digits) == 3:
        digits = "".join(ch * 2 for ch in digits)
    return tuple(int(digits[i : i + 2], 16) / 255 for i in (0, 2, 4))


def load_palette():
    if not THEME.is_file():
        fail(f"missing {THEME.relative_to(ROOT)}; run npm ci in apps/base/ui/assets")
    palette = {}
    for name, value in re.findall(r"--(color-[\w-]+):\s*([^;]+);", THEME.read_text()):
        colour = parse_oklch(value) or parse_hex(value)
        if colour:
            palette[name] = colour
    if "color-white" not in palette or "color-stone-400" not in palette:
        fail("Tailwind theme.css did not yield the stone palette")
    return palette


def declarations(block):
    found = {}
    for name, value in re.findall(r"--(color-[\w-]+):\s*([^;]+);", block):
        found[name] = " ".join(value.split())
    return found


def load_themes(css):
    theme = css.split("@media (prefers-color-scheme: dark)", 1)[0]
    rest = css.split("@media (prefers-color-scheme: dark)", 1)[1]
    media, _, after = rest.partition(":root[data-theme='dark']")
    attribute = after.split("/* Adopter accent", 1)[0]
    light = declarations(theme)
    dark_media = declarations(media)
    dark_attr = declarations(attribute)
    if dark_media != dark_attr:
        missing = sorted(set(dark_media) ^ set(dark_attr))
        differ = sorted(
            name for name in set(dark_media) & set(dark_attr) if dark_media[name] != dark_attr[name]
        )
        fail(f"the two dark theme blocks differ: missing {missing}, values {differ}")
    return light, dark_media


class Resolver:
    def __init__(self, palette, declared):
        self.palette = palette
        self.declared = declared
        self.cache = {}

    def __call__(self, name):
        if name in self.cache:
            return self.cache[name]
        if name not in self.declared and name not in self.palette:
            fail(f"unknown colour {name}")
        # A token that names another token keeps resolving through the theme.
        seen = set()
        current = name
        while current in self.declared and current not in seen:
            seen.add(current)
            value = self.declared[current]
            var = re.fullmatch(r"var\(--(color-[\w-]+)\)", value)
            if not var:
                break
            current = var.group(1)
        else:
            value = None
        if current in self.palette and (current not in self.declared or value is None):
            colour = self.palette[current]
        else:
            colour = self.expression(self.declared[current])
        self.cache[name] = colour
        return colour

    def expression(self, value):
        value = value.strip()
        parsed = parse_oklch(value) or parse_hex(value)
        if parsed:
            return parsed
        var = re.fullmatch(r"var\(--(color-[\w-]+)\)", value)
        if var:
            return self(var.group(1))
        mixed = re.fullmatch(
            r"color-mix\(in srgb, var\(--(color-[\w-]+)\) ([0-9.]+)%, (var\(--(color-[\w-]+)\)|transparent)\)",
            value,
        )
        if not mixed:
            fail(f"cannot resolve {value}")
        weight = float(mixed.group(2)) / 100
        left = self(mixed.group(1))
        if mixed.group(3) == "transparent":
            # Premultiplied mix with transparent, then over white is wrong:
            # the caller composites. Return the colour with an alpha marker
            # by mixing against the background later. Here return the solid
            # colour and let composite() apply the weight. Encode the weight
            # by returning a 4-tuple.
            return (*left, weight)
        right = self(mixed.group(4))
        return tuple(weight * a + (1 - weight) * b for a, b in zip(left, right))


def opaque(colour, background):
    """Composite a colour that may carry an alpha from a transparent mix."""
    if len(colour) == 3:
        return colour
    red, green, blue, alpha = colour
    return tuple(alpha * channel + (1 - alpha) * base for channel, base in zip((red, green, blue), background))


def check(label, foreground, background, minimum, failures):
    ratio = contrast(opaque(foreground, background), background)
    mark = "ok" if ratio + 1e-9 >= minimum else "FAIL"
    print(f"  {ratio:5.2f}  {mark:4}  {label}")
    if ratio + 1e-9 < minimum:
        failures.append(f"{label} is {ratio:.2f}:1, needs {minimum}:1")
    return ratio


def stylesheet():
    """app.css with each file it imports put where the import stands."""
    return re.sub(r'^@import "\./([\w-]+\.css)";$',
                  lambda found: APP.with_name(found[1]).read_text(), APP.read_text(), flags=re.M)


def main():
    palette = load_palette()
    css = stylesheet()
    light_decl, dark_decl = load_themes(css)
    # Focus and control-line are declared once and follow the theme's own
    # brand and ink roles, the way the browser resolves the variables.
    for name in ("color-focus", "color-control-line"):
        dark_decl.setdefault(name, light_decl[name])
    light = Resolver(palette, light_decl)
    dark = Resolver(palette, {**light_decl, **dark_decl})

    # The review measured these. If they drift, the conversion is wrong and
    # the new ratios cannot be trusted.
    white = palette["color-white"]
    stone100 = palette["color-stone-100"]
    lime600 = palette["color-lime-600"]
    expected = {
        "stone-400 on white": (contrast(palette["color-stone-400"], white), 2.59),
        "lime-600 on white": (contrast(lime600, white), 3.06),
        "lime-600 on stone-100": (contrast(lime600, stone100), 2.80),
    }
    for label, (ratio, target) in expected.items():
        if abs(ratio - target) > 0.03:
            fail(f"calibration {label} computed {ratio:.2f}, review measured {target:.2f}")

    failures = []
    light_surfaces = {
        "surface": light("color-surface"),
        "canvas": light("color-canvas"),
        "sidebar": light("color-surface-sidebar"),
        "sunken": light("color-surface-sunken"),
    }
    dark_surfaces = {
        "surface": dark("color-surface"),
        "canvas": dark("color-canvas"),
        "sidebar": dark("color-surface-sidebar"),
        "sunken": dark("color-surface-sunken"),
    }
    print("Light text")
    for role in TEXT:
        for surface, background in light_surfaces.items():
            check(f"{role} on {surface}", light(f"color-{role}"), background, TEXT_MIN, failures)
    for status in ("info", "success", "warning", "danger"):
        check(
            f"{status}-ink on {status}-surface",
            light(f"color-{status}-ink"),
            light(f"color-{status}-surface"),
            TEXT_MIN,
            failures,
        )
    print("Dark text")
    for role in TEXT:
        for surface, background in dark_surfaces.items():
            check(f"dark {role} on {surface}", dark(f"color-{role}"), background, TEXT_MIN, failures)
    for status in ("info", "success", "warning", "danger"):
        check(
            f"dark {status}-ink on {status}-surface",
            dark(f"color-{status}-ink"),
            dark(f"color-{status}-surface"),
            TEXT_MIN,
            failures,
        )

    print("Focus")
    for theme, resolver, surfaces in (
        ("light", light, light_surfaces),
        ("dark", dark, dark_surfaces),
    ):
        for surface, background in surfaces.items():
            check(f"{theme} focus on {surface}", resolver("color-focus"), background, UI_MIN, failures)

    print("Brand ink and focus under each accent")
    for accent in ACCENTS:
        steps = {step: palette[f"color-{accent}-{step}"] for step in ("50", "100", "400", "600", "950")}
        light_ink = steps["950"]
        dark_ink = steps["100"]
        light_focus = tuple(0.75 * a + 0.25 * b for a, b in zip(steps["600"], steps["950"]))
        dark_focus = tuple(0.75 * a + 0.25 * b for a, b in zip(steps["400"], steps["100"]))
        check(f"{accent} brand-ink on sidebar", light_ink, light_surfaces["sidebar"], TEXT_MIN, failures)
        check(f"{accent} brand-ink on brand-surface", light_ink, steps["50"], TEXT_MIN, failures)
        check(f"{accent} dark brand-ink on surface", dark_ink, dark_surfaces["surface"], TEXT_MIN, failures)
        check(f"{accent} dark brand-ink on brand-surface", dark_ink, steps["950"], TEXT_MIN, failures)
        for surface in ("surface", "sidebar", "sunken"):
            check(f"{accent} focus on {surface}", light_focus, light_surfaces[surface], UI_MIN, failures)
            check(f"{accent} dark focus on {surface}", dark_focus, dark_surfaces[surface], UI_MIN, failures)

    if failures:
        print("\n".join(failures), file=sys.stderr)
        sys.exit(1)
    print("contrast: passed")


if __name__ == "__main__":
    main()
