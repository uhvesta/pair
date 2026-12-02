//! A longer session, played slowly: in a small synthetic shop project, an
//! agent looks around (README, cart, pricing), then implements a discount,
//! wires it into the cart, adds a test and runs a command the human
//! confirms. It covers moving between files, pointing, selecting, typing,
//! one-batch lookahead and one undo step per edit, at 100 words a minute.
//!
//! By default it runs on the virtual clock like every other test: it is
//! deterministic and takes no real time to play. To watch it:
//!
//! ```sh
//! PAIR_WATCH=1 cargo test -p pair --test showcase vscode -- --nocapture
//! PAIR_WATCH=1 PAIR_WATCH_WPM=50 cargo test -p pair --test showcase vscode
//! ```
//!
//! `PAIR_WATCH=1` plays in real time, for a couple of minutes. Neovim runs
//! headless in tests, so VS Code is the one to watch.

use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use pair_testkit::{EditorKind, Launch, Session};
use serde_json::{Value, json};

const README: &str = "# shop

A tiny cart. `Cart.total()` should apply the discount code from `pricing.py`.
";

const INIT: &str = "from .cart import Cart
";

const PRICING: &str = "def apply_discount(amount, code):
    \"\"\"The price after a discount code.\"\"\"
    raise NotImplementedError
";

const CART: &str = "from .pricing import apply_discount


class Cart:
    def __init__(self):
        self.items = []
        self.code = None

    def add(self, name, price, qty=1):
        self.items.append((name, price, qty))

    def total(self):
        return sum(price * qty for _, price, qty in self.items)
";

const TEST: &str = "from shop import Cart


def test_empty_cart_is_free():
    assert Cart().total() == 0
";

const PRICING_DONE: &str = "def apply_discount(amount, code):
    \"\"\"The price after a discount code.\"\"\"
    codes = {\"SAVE10\": 0.10, \"HALF\": 0.50}
    return round(amount * (1 - codes.get(code, 0)), 2)
";

const CART_DONE: &str = "from .pricing import apply_discount


class Cart:
    def __init__(self):
        self.items = []
        self.code = None

    def add(self, name, price, qty=1):
        self.items.append((name, price, qty))

    def total(self):
        subtotal = sum(price * qty for _, price, qty in self.items)
        return apply_discount(subtotal, self.code)
";

const NEW_TEST: &str = "

def test_half_price_code():
    cart = Cart()
    cart.add(\"mug\", 12.0, qty=2)
    cart.code = \"HALF\"
    assert cart.total() == 12.0
";

const FILES: &[(&str, &str)] = &[
    ("README.md", README),
    ("src/shop/__init__.py", INIT),
    ("src/shop/pricing.py", PRICING),
    ("src/shop/cart.py", CART),
    ("tests/test_cart.py", TEST),
];

const PRICING_PY: &str = "src/shop/pricing.py";
const CART_PY: &str = "src/shop/cart.py";
const TEST_PY: &str = "tests/test_cart.py";

/// Play time allowed for one wait, in ms.
const BUDGET: u64 = 300_000;

fn watching() -> bool {
    std::env::var("PAIR_WATCH").is_ok_and(|v| v == "1")
}

fn wpm() -> f64 {
    std::env::var("PAIR_WATCH_WPM").ok().and_then(|s| s.parse().ok()).unwrap_or(100.0)
}

/// In watch mode, hold still long enough for a human to see the screen.
async fn linger(ms: u64) {
    if watching() {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

async fn now(s: &Session) -> Result<u64> {
    Ok(s.core_state().await?["now"].as_u64().unwrap_or(0))
}

/// Play `first`, queue `second` behind it (one-batch lookahead: its `step`
/// returns when it starts to play), and let both finish.
async fn play_two(s: &Session, first: Value, second: Value) -> Result<()> {
    let r = s.tool("step", first).await?;
    ensure!(r["status"] == "playing", "first batch: {r}");
    let (r, played) = tokio::join!(s.tool("step", second), async {
        s.wait_for("step_pending").await?;
        s.settle("idle", BUDGET).await
    });
    played?;
    let r = r?;
    ensure!(r["status"] == "playing", "second batch: {r}");
    Ok(())
}

async fn shop(s: &Session) -> Result<()> {
    let r = s.tool("start", json!({"task": "Apply discount codes in the cart"})).await?;
    ensure!(r["status"] == "started" && r["wpm"] == wpm().round() as u64, "start: {r}");
    let t0 = now(s).await?;

    // Look around, then fill in the stub.
    let explore = json!({"actions": [
        {"type": "say", "text": "Let me look around first. The README says what the cart should do."},
        {"type": "move", "file": "README.md", "find": "Cart.total()"},
        {"type": "point", "file": "README.md", "find": "apply the discount code", "label": "the task"},
        {"type": "move", "file": CART_PY, "find": "def total"},
        {"type": "point", "file": CART_PY, "find": "return sum", "label": "no discount yet"},
        {"type": "say", "text": "It imports apply_discount but never calls it. And that function is a stub."},
        {"type": "move", "file": PRICING_PY, "find": "def apply_discount"},
        {"type": "point", "file": PRICING_PY, "find": "raise NotImplementedError", "label": "stub"}
    ]});
    let pricing = json!({"actions": [
        {"type": "say", "text": "Two codes for now: SAVE10 and HALF. Unknown codes change nothing."},
        {"type": "select", "file": PRICING_PY, "find": "raise NotImplementedError"},
        {"type": "type", "text": "codes = {\"SAVE10\": 0.10, \"HALF\": 0.50}\n    return round(amount * (1 - codes.get(code, 0)), 2)"}
    ]});
    play_two(s, explore, pricing).await?;
    ensure!(s.buffer(PRICING_PY).await? == PRICING_DONE, "pricing: {:?}", s.buffer(PRICING_PY).await?);
    linger(1_000).await;

    // Back to the cart, then over to the tests.
    let cart = json!({"actions": [
        {"type": "say", "text": "Now Cart.total uses it."},
        {"type": "move", "file": CART_PY, "find": "def total"},
        {"type": "select", "file": CART_PY, "find": "return sum(price * qty for _, price, qty in self.items)"},
        {"type": "type", "text": "subtotal = sum(price * qty for _, price, qty in self.items)\n        return apply_discount(subtotal, self.code)"}
    ]});
    let test = json!({"actions": [
        {"type": "say", "text": "And a test for the HALF code."},
        {"type": "move", "file": TEST_PY, "find": "def test_empty_cart_is_free"},
        {"type": "type", "file": TEST_PY, "line": 6, "col": 1, "text": NEW_TEST},
        {"type": "point", "file": TEST_PY, "find": "assert cart.total() == 12.0", "label": "24 halved"}
    ]});
    play_two(s, cart, test).await?;
    let typed = now(s).await? - t0;
    ensure!(s.buffer(CART_PY).await? == CART_DONE, "cart: {:?}", s.buffer(CART_PY).await?);
    let want_test = format!("{TEST}{NEW_TEST}");
    ensure!(s.buffer(TEST_PY).await? == want_test, "test: {:?}", s.buffer(TEST_PY).await?);
    linger(1_000).await;

    // A command waits for the human, however long they take.
    let r = s
        .tool(
            "step",
            json!({"actions": [
                {"type": "say", "text": "Let me check the cart calls it."},
                {"type": "run", "command": format!("grep -c apply_discount {CART_PY}")}
            ]}),
        )
        .await?;
    ensure!(r["status"] == "playing", "run: {r}");
    s.settle("command_requested", BUDGET).await?;
    linger(2_500).await;
    s.user("decide", json!({"decision": "run"})).await?;
    let l = s.tool("listen", json!({"timeout_s": 600})).await?;
    let cmd = l["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["kind"] == "command")
        .ok_or(anyhow!("no command event: {l}"))?;
    ensure!(cmd["exit_code"] == 0 && cmd["output"].as_str().unwrap_or("").trim() == "2", "{cmd}");
    s.settle("idle", BUDGET).await?;

    let (r, ended) = tokio::join!(
        s.tool("end", json!({"summary": "Discount codes now apply in Cart.total, with a test."})),
        async {
            s.wait_for("end_pending").await.ok();
            s.settle("no_session", BUDGET).await
        }
    );
    ended?;
    ensure!(r?["status"] == "ended", "end");
    linger(2_500).await;

    // The agent visited every file it read or changed.
    let ed = s.editor_state().await?;
    for f in ["README.md", CART_PY, PRICING_PY, TEST_PY] {
        ensure!(ed["buffers"].get(s.path(f)).is_some(), "{f} was never opened: {}", ed["buffers"]);
    }
    // Saved, and each edit is one undo step.
    for (f, want) in [(PRICING_PY, PRICING_DONE), (CART_PY, CART_DONE), (TEST_PY, want_test.as_str())] {
        let disk = std::fs::read_to_string(s.root.join(f))?;
        ensure!(disk == want, "{f} on disk: {disk:?}");
    }
    ensure!(s.undo(CART_PY).await? == CART, "one undo restores the cart");
    ensure!(s.undo(PRICING_PY).await? == PRICING, "one undo restores pricing");

    // 100 WPM is 120 ms a character, so typing ~300 characters alone takes
    // well over half a minute of play time.
    eprintln!("{}: the session took {:.1} s of play time at {} WPM", s.kind.name(), typed as f64 / 1000.0, wpm());
    if !watching() {
        ensure!(typed > 40_000, "played too fast: {typed} ms");
    }
    Ok(())
}

fn run(kind: EditorKind) {
    if pair_testkit::skip(kind) {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let bin = pair_testkit::pair_bin(env!("CARGO_BIN_EXE_pair"));
    rt.block_on(async {
        let launch = Launch {
            files: FILES,
            open: &["README.md"],
            settings: json!({"wpm": wpm()}),
            real_clock: watching(),
            ..Launch::default()
        };
        let s = Session::launch(kind, &bin, launch).await?;
        let limit = if watching() { 900 } else { 180 };
        let r = tokio::time::timeout(Duration::from_secs(limit), shop(&s)).await;
        let log = s.log();
        s.shutdown().await?;
        match r {
            Ok(r) => r.map_err(|e| anyhow!("{e:#}\n--- editor log ---\n{log}")),
            Err(_) => Err(anyhow!("timed out\n--- editor log ---\n{log}")),
        }
    })
    .unwrap();
}

#[test]
fn fake() {
    run(EditorKind::Fake);
}

#[test]
fn nvim() {
    run(EditorKind::Nvim);
}

#[test]
fn vscode() {
    run(EditorKind::Vscode);
}
