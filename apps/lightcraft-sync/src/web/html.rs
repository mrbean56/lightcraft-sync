//! Server-rendered HTML: escaping, the shared layout and the little formatting helpers every page
//! uses. No template engine and no external assets; the stylesheet and the two small scripts are
//! inline, so the binary is the whole UI.

/// Escape text for HTML text and quoted attribute values.
pub(crate) fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const NAV: [(&str, &str); 8] = [
    ("/", "Dashboard"),
    ("/pairing", "Pairing"),
    ("/devices", "Devices"),
    ("/lease", "Lease"),
    ("/storage", "Storage"),
    ("/logs", "Logs"),
    ("/settings", "Settings"),
    ("/account", "Account"),
];

/// The whole document. `csrf` is `None` on the two pages reachable before a login (they have no
/// session to put in the logout form).
pub(crate) fn page(hub: &str, title: &str, current: &str, csrf: Option<&str>, body: &str) -> String {
    let nav = match csrf {
        None => String::new(),
        Some(csrf) => {
            let mut nav = String::from("<nav>");
            for (path, label) in NAV {
                let class = if path == current { " class=\"on\"" } else { "" };
                nav.push_str(&format!("<a href=\"{path}\"{class}>{label}</a>"));
            }
            nav.push_str(&format!(
                "</nav><form method=\"post\" action=\"/logout\" class=\"logout\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button type=\"submit\" class=\"link\">Sign out</button></form>",
                esc(csrf)
            ));
            nav
        }
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex,nofollow\">\
         <title>{title} — LightCraft Sync</title><style>{CSS}</style></head>\
         <body><header><a class=\"brand\" href=\"/\">LightCraft&nbsp;Sync</a><span class=\"hub\">{hub}</span>{nav}</header>\
         <main><h1>{title}</h1>{body}</main>\
         <footer>Local administration of one LightCraft Sync hub.</footer><script>{SCRIPT}</script></body></html>",
        title = esc(title),
        hub = esc(hub),
    )
}

/// A card grid row.
pub(crate) fn cards(items: &[(&str, String, String)]) -> String {
    let mut out = String::from("<div class=\"grid\">");
    for (label, value, hint) in items {
        out.push_str(&format!("<section class=\"card\"><h2>{}</h2><p class=\"value\">{value}</p><p class=\"hint\">{hint}</p></section>", esc(label)));
    }
    out.push_str("</div>");
    out
}

pub(crate) fn badge(text: &str, tone: &str) -> String {
    format!("<span class=\"badge {}\">{}</span>", esc(tone), esc(text))
}

/// A table whose cells are already escaped HTML (they may hold badges or forms).
pub(crate) fn table(headers: &[&str], rows: &[Vec<String>], empty: &str) -> String {
    if rows.is_empty() {
        return format!("<p class=\"empty\">{}</p>", esc(empty));
    }
    let mut out = String::from("<div class=\"scroll\"><table><thead><tr>");
    for header in headers {
        out.push_str(&format!("<th>{}</th>", esc(header)));
    }
    out.push_str("</tr></thead><tbody>");
    for row in rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str("<td>");
            out.push_str(cell);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    out
}

/// Label/value rows; values are escaped here.
pub(crate) fn kv(rows: &[(&str, String)]) -> String {
    let mut out = String::from("<div class=\"scroll\"><table class=\"kv\"><tbody>");
    for (label, value) in rows {
        out.push_str(&format!("<tr><th>{}</th><td>{}</td></tr>", esc(label), esc(value)));
    }
    out.push_str("</tbody></table></div>");
    out
}

pub(crate) fn post(action: &str, csrf: &str, inner: &str) -> String {
    post_class(action, csrf, "", inner)
}

pub(crate) fn post_class(action: &str, csrf: &str, class: &str, inner: &str) -> String {
    format!(
        "<form method=\"post\" action=\"{}\"{}><input type=\"hidden\" name=\"csrf\" value=\"{}\">{inner}</form>",
        esc(action),
        if class.is_empty() { String::new() } else { format!(" class=\"{}\"", esc(class)) },
        esc(csrf)
    )
}

pub(crate) fn notice(text: &str, tone: &str) -> String {
    format!("<p class=\"notice {}\" role=\"status\">{}</p>", esc(tone), esc(text))
}

pub(crate) fn mono(text: &str) -> String {
    format!("<code>{}</code>", esc(text))
}

/// "3 h ago" from two Unix-millisecond timestamps; no calendar arithmetic.
pub(crate) fn ago(now_ms: u64, then_ms: u64) -> String {
    if then_ms == 0 {
        return "never".into();
    }
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    match secs {
        0..=59 => format!("{secs} s ago"),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

/// "in 45 s" / "expired" for an absolute Unix-millisecond deadline.
pub(crate) fn until(now_ms: u64, then_ms: u64) -> String {
    if then_ms <= now_ms {
        return "expired".into();
    }
    let secs = (then_ms - now_ms) / 1000;
    match secs {
        0..=59 => format!("in {secs} s"),
        60..=3599 => format!("in {} min", secs / 60),
        _ => format!("in {} h", secs / 3600),
    }
}

/// Time of day from a Unix-millisecond timestamp, in UTC (the hub keeps no local clock for logs).
pub(crate) fn clock_utc(ms: u64) -> String {
    let day = (ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}", day / 3600, (day % 3600) / 60, day % 60)
}

pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

const CSS: &str = r#"
:root{color-scheme:light dark;--bg:#f5f6f8;--panel:#fff;--ink:#16181d;--muted:#5c6470;--line:#e1e4ea;--accent:#2b6cb0;--danger:#b42318;--ok:#067647;--warn:#b54708;--code:#eef1f5}
@media (prefers-color-scheme:dark){:root{--bg:#14161a;--panel:#1b1e24;--ink:#e7e9ee;--muted:#9aa3b2;--line:#2c313a;--accent:#7aa7e0;--danger:#f27a70;--ok:#78d0a6;--warn:#f0b45c;--code:#232830}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--ink);font:15px/1.55 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
header{display:flex;gap:.75rem 1.25rem;align-items:center;flex-wrap:wrap;padding:.7rem 1.1rem;background:var(--panel);border-bottom:1px solid var(--line);position:sticky;top:0;z-index:2}
.brand{color:var(--ink);font-weight:700;text-decoration:none;letter-spacing:.01em}
.hub{color:var(--muted);font-size:.9rem}
nav{display:flex;gap:.15rem;flex-wrap:wrap;margin-left:auto}
nav a{color:var(--muted);text-decoration:none;padding:.3rem .6rem;border-radius:6px;font-size:.92rem}
nav a:hover{background:var(--code);color:var(--ink)}
nav a.on{background:var(--accent);color:#fff}
.logout{margin:0}
.link{background:none;border:0;color:var(--accent);cursor:pointer;font:inherit;padding:.3rem .4rem}
main{max-width:1100px;margin:0 auto;padding:1.4rem 1.1rem 3rem}
h1{font-size:1.45rem;margin:.2rem 0 1.1rem}
h2{font-size:.78rem;text-transform:uppercase;letter-spacing:.06em;color:var(--muted);margin:0 0 .45rem}
.grid{display:grid;gap:1rem;grid-template-columns:repeat(auto-fit,minmax(210px,1fr));margin-bottom:1.25rem}
.card{background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:.9rem 1rem}
.card .value{font-size:1.3rem;font-weight:600;margin:0 0 .2rem;overflow-wrap:anywhere}
.card .hint{color:var(--muted);font-size:.85rem;margin:0}
section.block{background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:1rem 1.1rem;margin-bottom:1.25rem}
.scroll{overflow-x:auto}
table{border-collapse:collapse;width:100%;font-size:.93rem}
th,td{text-align:left;padding:.5rem .6rem;border-bottom:1px solid var(--line);vertical-align:middle;white-space:nowrap}
thead th{font-size:.75rem;text-transform:uppercase;letter-spacing:.05em;color:var(--muted);font-weight:600}
tbody tr:last-child td{border-bottom:0}
table.kv th{width:16rem;color:var(--muted);font-weight:500;text-transform:none;letter-spacing:0;white-space:normal}
table.kv td{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;white-space:normal;overflow-wrap:anywhere}
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.87em;background:var(--code);padding:.1rem .3rem;border-radius:4px;overflow-wrap:anywhere}
.badge{display:inline-block;padding:.08rem .5rem;border-radius:999px;font-size:.78rem;font-weight:600;border:1px solid transparent}
.badge.on,.badge.ok{color:var(--ok);border-color:currentColor}
.badge.off,.badge.muted{color:var(--muted);border-color:var(--line)}
.badge.warn{color:var(--warn);border-color:currentColor}
.badge.danger{color:var(--danger);border-color:currentColor}
input[type=text],input[type=password],input[type=number]{font:inherit;color:var(--ink);background:var(--bg);border:1px solid var(--line);border-radius:7px;padding:.4rem .55rem;min-width:0}
input:focus-visible,button:focus-visible,a:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
label.field{display:block;margin:.8rem 0}
label.field span{display:block;font-size:.85rem;color:var(--muted);margin-bottom:.3rem}
label.field input{width:100%;max-width:26rem}
button{font:inherit;cursor:pointer;border-radius:7px;padding:.42rem .85rem;border:1px solid var(--line);background:var(--code);color:var(--ink)}
button.primary{background:var(--accent);border-color:var(--accent);color:#fff;font-weight:600}
button.danger{color:var(--danger);border-color:var(--danger);background:transparent;font-weight:600}
button.small{padding:.2rem .55rem;font-size:.85rem}
button:disabled{opacity:.55;cursor:default}
.actions{display:flex;gap:.6rem;flex-wrap:wrap;align-items:center;margin-top:.6rem}
form.inline{display:inline-flex;gap:.45rem;align-items:center;margin:0}
form.inline input{width:12rem}
.notice{border-radius:8px;padding:.6rem .8rem;margin:0 0 1rem;border:1px solid var(--line);background:var(--panel)}
.notice.ok{border-color:var(--ok);color:var(--ok)}
.notice.error{border-color:var(--danger);color:var(--danger)}
.notice.warn{border-color:var(--warn);color:var(--warn)}
.empty{color:var(--muted);margin:.4rem 0}
.qr{background:#fff;border:1px solid var(--line);border-radius:10px;padding:10px;width:min(250px,100%)}
.qr svg{display:block;width:100%;height:auto;image-rendering:pixelated}
.pin{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:2.1rem;letter-spacing:.22em;font-weight:700;margin:.4rem 0}
.muted{color:var(--muted)}
.logs{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.83rem;line-height:1.45;white-space:pre-wrap;overflow-wrap:anywhere;max-height:34rem;overflow:auto;background:var(--code);border-radius:8px;padding:.8rem}
footer{color:var(--muted);font-size:.8rem;text-align:center;padding:0 1rem 2rem}
.small{font-size:.86rem;color:var(--muted)}
@media (max-width:640px){nav{margin-left:0;width:100%}table.kv th{width:auto}h1{font-size:1.25rem}}
"#;

/// The confirmation script: every destructive button carries `data-confirm`, and the pairing page
/// polls its PIN state. Both are small and inline (the CSP allows only inline script and style).
pub(crate) const SCRIPT: &str = r#"
document.addEventListener('submit',function(e){var b=e.submitter;if(b&&b.dataset.confirm&&!confirm(b.dataset.confirm))e.preventDefault();});
(function(){var box=document.getElementById('pin-live');if(!box)return;var url=box.dataset.status;
function show(d){var html='';
if(d.active&&d.pin){html='<p class="pin">'+d.pin+'</p><p class="small">Expires '+d.until+', '+d.attempts+' attempt'+(d.attempts===1?'':'s')+' left. Enter it on the device.</p>';}
else if(d.outcome){html='<p class="notice '+(d.ok?'ok':'error')+'">'+d.outcome+'</p>';}
else{html='<p class="muted">No PIN is active. Create one above.</p>';}
box.innerHTML=html;}
function poll(){fetch(url,{cache:'no-store',credentials:'same-origin'}).then(function(r){return r.json()}).then(show).catch(function(){});}
poll();setInterval(poll,2000);})();
"#;
