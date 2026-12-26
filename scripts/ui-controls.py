"""Check literal control declarations. Leave dynamic copy and task ordering to page review."""
import re

VAGUE = r'Everything else|Shape|Extra fields|Other figures|Additional details|Metadata'
CODE = re.compile(r'(?:country(?:_code|_iso)?|currency(?:_code)?|time_?zone|locale(?:_code)?)$', re.I)
FIELD = re.compile(r'\b(Field::(?:in_form|named)|InlineField::new)\s*\(')
CONTROL = re.compile(r'\b(Card|ExpandableCard|SectionHeading|Fold|Tab|IconButton|Button)\s*\{')
SETTER = re.compile(r'\s*\.\w+\s*\(')
TOKEN = re.compile(r'"(?:[^"\\]|\\.)*"|[,(){}\[\]]')
HEADING = re.compile(rf'\b(?:Tab::(?:button|patch|link)|BuiltinColumn::new)\s*\([^;]{{0,240}}?"(?:{VAGUE})"')
NAME = "Name what the heading or column contains (DESIGN.md, Record pages)."
PICK = "Use a searchable CountryField, CurrencyField, LocaleField, TimeZoneField or record picker for a code or id."
ICON = "Use IconButton::delete, edit, duplicate or archive for row actions. Close only dismisses an overlay."
CLOSE = re.compile(r'\bIconButton::new\s*\(\s*"close"\s*,\s*(?:&?format!\(\s*)?"(?:Delete|Remove|Cancel|Discard)\b', re.I)
RAW_ICON = re.compile(r'\bIconButton::new\s*\(\s*"(?:trash|pencil|x-mark)"')


def end(text, start, parts=None):
    """One constructor or literal, including nested calls but excluding the next control."""
    depth = 1
    for token in TOKEN.finditer(text, start):
        if token[0] == ',' and depth == 1 and parts is not None:
            parts.append(text[start:token.start()].strip())
            start = token.end()
        elif token[0] in '([{':
            depth += 1
        elif token[0] in ')]}':
            depth -= 1
            if not depth:
                if parts is not None:
                    parts.append(text[start:token.start()].strip())
                return token.end()
    return len(text)


def fields(text):
    for match in FIELD.finditer(text):
        parts = []
        stop = end(text, match.end(), parts)
        # Include chained setters, even across lines, but never another field.
        while setter := SETTER.match(text, stop):
            stop = end(text, setter.end())
        control = text[match.start():stop]
        if 'InputKind::Hidden' in control:
            continue
        prefix = text[max(0, match.start()-160):match.start()]
        if re.search(r'\.form_choice\(\s*$', prefix):
            continue
        inline = match[1] == 'InlineField::new'
        hint = ''
        if inline:
            if re.search(r'(?:\.inline|InlineChoice\s*\{\s*field:)\s*\(?\s*$', prefix):
                continue
            binding = re.search(r'let (?:mut )?(\w+)\s*=\s*$', prefix)
            if binding:
                var = binding[1]
                following = text[stop:stop+1200].split('let ' + var + ' =', 1)[0]
                assigned = re.search(rf'\b{var}\.hint\s*=\s*"([^"]+)"', following)
                if assigned:
                    hint = assigned[1]
                if re.search(rf'InlineChoice\s*\{{[^}}]*\b{var}\b|\.inline\(\s*{var}\b', following):
                    continue
        offset = 0 if match[1] == 'Field::named' else 1
        key = parts[offset].strip().strip('"') if len(parts) > offset else ''
        label = re.search(r'\.label\(\s*"([^"]+)"', control)
        words = label[1] if label else ''
        if key == 'country' and 'Country name' in control:
            continue  # The catalogue editor changes the name itself.
        if inline and len(parts) > 2:
            words = parts[2].strip().strip('"').removeprefix('Edit ')
        key = key.rstrip(']').split('[')[-1]
        label_key = words.lower().replace(' ', '_')
        typed_id = (key.endswith('_id') or label_key.endswith('_id')) and 'InputKind::Select' not in control
        if re.search(r'\bJSON\b', f'{words} {hint}', re.I) or re.search(r'\.hint\(\s*"[^"]*\bJSON\b', control, re.I):
            yield match.start(), "Offer typed fields instead of asking someone to edit JSON."
        elif CODE.fullmatch(key) or CODE.fullmatch(label_key) or typed_id:
            yield match.start(), PICK
        elif ((key == 'date' or key.endswith('_date') or re.search(r'\bdate\b|YYYY-MM-DD', words, re.I))
              and not re.search(r'input_type\("date|InputKind::(?:Date|Select)', control)):
            yield match.start(), 'Use InputKind::Date or inline input_type("date") with a formatted date.'


def controls(text):
    for match in re.finditer(r'\bHistory::new\s*\(', text):
        statement = text[text.rfind(';', 0, match.start())+1:match.start()]
        after = text[end(text, match.end()):].split(';', 1)[0]
        if 'ExpandableCard' not in statement and '.expandable_card(' not in after:
            yield match.start(), "Use History::expandable_card for a secondary timeline."
    for pattern, message in [(HEADING, NAME), (CLOSE, ICON), (RAW_ICON, ICON)]:
        for match in pattern.finditer(text):
            yield match.start(), message
    for match in CONTROL.finditer(text):
        kind = match[1]
        body = text[match.end():end(text, match.end())]
        if kind == 'IconButton':
            if 'IconKind::Danger' in body and re.search(r'(?:new\(|icon:)\s*"close"', body):
                yield match.start(), ICON
            if re.search(r'icon:\s*"(?:trash|pencil|x-mark)"', body):
                yield match.start(), ICON
        elif kind == 'Button':
            if re.search(r'body:\s*Html::text\(\s*"(?:Close|Copy|Cut|Paste)"', body):
                yield match.start(), "Use the shared icon action for Close, Copy, Cut or Paste."
            if 'PageVariant::Detail' in text and re.search(r'body:\s*Html::text\(\s*"Edit"', body):
                yield match.start(), "Use inline facts on a record page."
            if re.search(r'body:\s*Html::text\([^;]*?"(?:Activate|Deactivate|Enable|Disable)"', body):
                yield match.start(), "Use Toggle for an on/off setting."
        else:
            if re.search(rf'\b(?:title|label):\s*(?:Html::text\()?\s*"(?:{VAGUE})"', body):
                yield match.start(), NAME


def problems(path, text):
    if path.startswith('apps/base/ui/') or 'examples' in path.split('/'):
        return []
    if path.endswith('.html'):
        text = re.sub(r'{#.*?#}', lambda m: '\n' * m[0].count('\n'), text, flags=re.S)
        found = []
        for match in re.finditer(r'::(icon_button|card|section_heading|fold|expandable_card|button)\((.*?)%}', text, re.S):
            args = match[2]
            line = text.count('\n', 0, match.start())+1
            if match[1] == 'icon_button':
                if (re.search(r'icon\s*=\s*"(?:trash|pencil|x-mark)"', args)
                    or ('icon="close"' in args and ('IconKind::Danger' in args or re.search(r'label="(?:Remove|Delete|Cancel)\b', args)))):
                    found.append((line, ICON))
            elif match[1] == 'button':
                label = text[match.end():].split('{%', 1)[0].strip()
                if label in ('Close', 'Copy', 'Cut', 'Paste'):
                    found.append((line, "Use the shared icon action for Close, Copy, Cut or Paste."))
                elif label in ('Enable', 'Disable', 'Activate', 'Deactivate'):
                    found.append((line, "Use Toggle for an on/off setting."))
            elif re.search(rf'title\s*=\s*"(?:{VAGUE})"', args):
                found.append((line, NAME))
        return sorted(set(found))
    if not path.endswith('.rs'):
        return []
    text = re.sub(r'(?m)^[ \t]*//.*$', '', text)
    return sorted(set((text.count('\n', 0, pos)+1, message)
                      for check in (fields, controls) for pos, message in check(text)))
