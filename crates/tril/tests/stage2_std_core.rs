//! Stage 2 acceptance tests:
//! `std.cmp`, `std.ops`, `Clone`, generic `std.collections` (`Map`, `Set`, `Deque`, `Heap`, `StringBuilder`),
//! complete `list<T>` methods + HOFs, generic `std.algo`, and removal of legacy monomorphic APIs.

#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::ExecState;
use memory_host::execute_with_mem;

fn run_tril(src: &str) -> (i64, String) {
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    let stderr = String::from_utf8_lossy(&capture.stderr);
    assert_eq!(
        state,
        ExecState::Halted,
        "unexpected VM state: {state:?}\nstderr:\n{stderr}"
    );
    let out = String::from_utf8_lossy(&capture.stdout).into_owned();
    (code, out)
}

#[test]
fn std_cmp_and_ops_protocols_and_prelude_interop() {
    let src = r#"
use std.cmp
use std.cmp.{Eq, Ord, Hash}
use std.ops.*

struct Boxed : Add + Sub + Mul + Div + Mod + Neg + Ord + Eq + Hash + Clone {
    pub val v: i27

    func add(self, rhs: Self) -> Self { return Boxed { v: self.v + rhs.v } }
    func sub(self, rhs: Self) -> Self { return Boxed { v: self.v - rhs.v } }
    func mul(self, rhs: Self) -> Self { return Boxed { v: self.v * rhs.v } }
    func div(self, rhs: Self) -> Self { return Boxed { v: self.v / rhs.v } }
    func rem(self, rhs: Self) -> Self { return Boxed { v: self.v % rhs.v } }
    func neg(self) -> Self { return Boxed { v: -self.v } }
    func eq(self, other: Self) -> bool { return self.v == other.v }
    func cmp(self, other: Self) -> trit { return self.v.cmp(other.v) }
    func hash(self) -> i27 { return self.v * 73 + 7 }
    func clone(self) -> Self { return Boxed { v: self.v } }
}

func main() -> i27 {
    assert(cmp.compare(3, 5) == cmp.LESS)
    assert(cmp.compare(5, 5) == cmp.EQUAL)
    assert(cmp.compare(9, 5) == cmp.GREATER)
    assert(cmp.equals("ab", "ab"))
    assert(!cmp.equals("ab", "ac"))
    assert_eq(cmp.min("zebra", "apple"), "apple")
    assert_eq(cmp.max("zebra", "apple"), "zebra")
    assert_eq(cmp.clamp(15, 0, 10), 10)
    assert_eq(cmp.clamp(-3, 0, 10), 0)
    assert_eq(cmp.clamp(4, 0, 10), 4)
    assert_eq(cmp.hash_of("abc"), "abc".hash())

    assert_eq(apply_add(10, 4), 14)
    assert_eq(apply_sub(10, 4), 6)
    assert_eq(apply_mul(10, 4), 40)
    assert_eq(apply_div(10, 4), 2)
    assert_eq(apply_rem(10, 4), 2)
    assert_eq(apply_neg(10), -10)

    val a = Boxed { v: 11 }
    val b = Boxed { v: 3 }
    assert(apply_add(a, b) == Boxed { v: 14 })
    assert(apply_sub(a, b) == Boxed { v: 8 })
    assert(apply_mul(a, b) == Boxed { v: 33 })
    assert(apply_div(a, b) == Boxed { v: 3 })
    assert(apply_rem(a, b) == Boxed { v: 2 })
    assert(apply_neg(b) == Boxed { v: -3 })
    assert(cmp.min(a, b) == b)
    assert(cmp.max(a, b) == a)
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);
}

#[test]
fn std_collections_map_and_set() {
    let src = r##"
use std.collections.{Map, Set}
use std.io.println

var DROP_TOTAL: i27 = 0

struct Resource {
    id: i27
    func drop(var self) -> unit {
        DROP_TOTAL += self.id
    }
}

struct CustomKey : Eq + Hash + Clone {
    pub val k: i27
    func eq(self, other: Self) -> bool { return self.k == other.k }
    func hash(self) -> i27 { return self.k * 2654435761 + 17 }
    func clone(self) -> Self { return CustomKey { k: self.k } }
}

func test_raii_map() -> Result<unit, Error> {
    var rm = Map<i27, Resource>.new()
    val _a = rm.insert(1, Resource { id: 10 })?
    val _b = rm.insert(2, Resource { id: 20 })?
    val _rep = rm.insert(1, Resource { id: 5 })?
    assert_eq(DROP_TOTAL, 10)
    assert(rm.remove(2))
    assert_eq(DROP_TOTAL, 30)
    rm.clear()
    assert_eq(DROP_TOTAL, 35)
    val _c = rm.insert(3, Resource { id: 7 })?
    return Ok
}

func main() -> Result<i27, Error> {
    test_raii_map()?
    assert_eq(DROP_TOTAL, 42)

    // Map<K, V> with Index/IndexMut, tuple key, custom key, entries/values/keys
    var m = Map<(i27, string), string>.with_capacity(8)?
    m[(1, "one")] = "alpha"
    m[(2, "two")] = "beta"
    m[(1, "one")] = "ALPHA"
    assert_eq(m[(1, "one")], "ALPHA")
    assert_eq(m[(2, "two")], "beta")
    assert_eq(m.len(), 2)
    val ks = m.keys()?
    val vs = m.values()?
    val es = m.entries()?
    assert_eq(ks.len(), 2)
    assert_eq(vs.len(), 2)
    assert_eq(es.len(), 2)

    var cm = Map<CustomKey, i27>.new()
    for i in 0..24 {
        val _ins = cm.insert(CustomKey { k: i }, i * 3)?
    }
    assert_eq(cm.len(), 24)
    assert_eq(cm[CustomKey { k: 19 }], 57)
    assert(cm.remove(CustomKey { k: 5 }))
    assert(!cm.contains(CustomKey { k: 5 }))

    // Set<(i27, string)>
    var s = Set<(i27, string)>.new()
    assert(s.insert((1, "x"))?)
    assert(!s.insert((1, "x"))?)
    assert(s.insert((2, "y"))?)
    assert(s.contains((1, "x")))
    assert(s.remove((1, "x")))
    assert_eq(s.values()?.len(), 1)

    println("map_set_ok")
    return Ok(0)
}
"##;
    let (code, out) = run_tril(src);
    assert_eq!(code, 0);
    assert_eq!(out, "map_set_ok\n");
}

#[test]
fn std_collections_deque_heap_and_string_builder() {
    let src = r##"
use std.collections.{Deque, Heap, StringBuilder}
use std.option.Option
use std.io.println

struct TaskItem : Ord + Eq + Clone {
    pub val prio: i27
    pub val name: string
    func eq(self, other: Self) -> bool { return self.prio == other.prio and self.name == other.name }
    func cmp(self, other: Self) -> trit {
        if self.prio != other.prio { return self.prio.cmp(other.prio) }
        return self.name.cmp(other.name)
    }
    func clone(self) -> Self { return TaskItem { prio: self.prio, name: self.name.clone() } }
}

struct ShowNum : Display {
    v: i27
    func fmt(self) -> string { return "#${self.v}" }
}

func main() -> Result<i27, Error> {
    // Deque<string>
    var dq = Deque<string>.new()
    assert(dq.is_empty())
    dq.push_back("b")?
    dq.push_front("a")?
    dq.push_back("c")?
    assert_eq(dq.len(), 3)
    assert_eq(dq.front().unwrap_or("?"), "a")
    assert_eq(dq.back().unwrap_or("?"), "c")
    assert_eq(dq.pop_front().unwrap_or("?"), "a")
    assert_eq(dq.pop_back().unwrap_or("?"), "c")
    assert_eq(dq.pop_back().unwrap_or("?"), "b")
    assert(dq.pop_front().is_none())

    // Heap<string> and Heap<TaskItem>
    var sh = Heap<string>.new()
    sh.push("pear")?
    sh.push("apple")?
    sh.push("orange")?
    assert_eq(sh.peek().unwrap_or("?"), "apple")
    assert_eq(sh.pop().unwrap_or("?"), "apple")
    assert_eq(sh.pop().unwrap_or("?"), "orange")
    assert_eq(sh.pop().unwrap_or("?"), "pear")

    var th = Heap<TaskItem>.new()
    th.push(TaskItem { prio: 5, name: "low" })?
    th.push(TaskItem { prio: 1, name: "b" })?
    th.push(TaskItem { prio: 1, name: "a" })?
    assert_eq(th.pop().unwrap_or(TaskItem { prio: 9, name: "?" }).name, "a")
    assert_eq(th.pop().unwrap_or(TaskItem { prio: 9, name: "?" }).name, "b")
    assert_eq(th.pop().unwrap_or(TaskItem { prio: 9, name: "?" }).prio, 5)

    // StringBuilder
    var sb = StringBuilder.with_capacity(8)?
    assert_eq(sb.build()?, "")
    sb.push_str("val=")?
    sb.push<i27>(42)?
    sb.push_byte(44 to i9)?
    sb.push<ShowNum>(ShowNum { v: 7 })?
    sb.push_line("!")?
    val built = sb.to_string()?
    assert_eq(built, "val=42,#7!\n")
    sb.clear()
    assert(sb.is_empty())
    assert_eq(sb.build()?, "")

    println("collections_ok")
    return Ok(0)
}
"##;
    let (code, out) = run_tril(src);
    assert_eq!(code, 0);
    assert_eq!(out, "collections_ok\n");
}

#[test]
fn list_methods_mutation_clone_extend_and_hofs() {
    let src = r#"
use std.math

var ITEM_DROPS: i27 = 0

struct BoxedRes {
    pub val id: i27
    func drop(var self) -> unit {
        ITEM_DROPS += self.id
    }
}

func make_res_list() -> list<BoxedRes> {
    var out = list<BoxedRes>.new()
    out.push(BoxedRes { id: 4 })
    out.push(BoxedRes { id: 6 })
    return out
}

func test_list_move_and_drop() -> unit {
    var xs = list<BoxedRes>.new()
    xs.push(BoxedRes { id: 1 })
    xs.push(BoxedRes { id: 2 })
    xs.insert(1, BoxedRes { id: 10 })
    val removed = xs.remove(1)
    assert_eq(removed.id, 10)
    // `removed` drops at end of block or before; check extend(move ...) and extend(rvalue)
    var more = list<BoxedRes>.new()
    more.push(BoxedRes { id: 3 })
    xs.extend(move more)
    xs.extend(make_res_list())
    assert_eq(xs.len(), 5)
}

func main() -> i27 {
    test_list_move_and_drop()
    assert_eq(ITEM_DROPS, 26)

    // insert, remove, swap, reserve, clone, extend (Copy + Move Clone)
    var nums = list<i27>.new()
    nums.reserve(8)
    assert(nums.cap() >= 8)
    nums.push(10)
    nums.push(30)
    nums.insert(1, 20)
    nums.insert(0, 5)
    nums.insert(4, 40)
    assert_eq(nums.len(), 5)
    assert_eq(nums.remove(0), 5)
    assert_eq(nums.remove(2), 30)
    nums.swap(0, 2)
    assert_eq(nums[0], 40)
    assert_eq(nums[1], 20)
    assert_eq(nums[2], 10)

    val nums_copy = nums.clone()
    nums.extend(nums_copy)
    assert_eq(nums.len(), 6)

    var words = list<string>.new()
    words.push("one")
    words.push("two")
    val words_clone = words.clone()
    words.extend(words_clone)
    assert_eq(words.len(), 4)
    assert_eq(words[2], "one")

    // for_each, for_each_mut, map, filter, fold
    var sum: i27 = 0
    nums.for_each(|x| { sum += x })
    assert_eq(sum, 140)

    var delta: i27 = 1
    nums.for_each_mut(|var x| { x += delta })
    assert_eq(nums[0], 41)

    val doubled = nums.map(|x| x * 2)
    assert_eq(doubled[0], 82)
    val labels = nums.map<string>(|x| "v=${x}")
    assert_eq(labels[0], "v=41")

    val big = nums.filter(|x| x > 25)
    assert_eq(big.len(), 2)
    val matching_words = words.filter(|w| w == "two")
    assert_eq(matching_words.len(), 2)

    val folded = nums.fold(100, |acc, x| acc + x)
    assert_eq(folded, 246)
    val joined = words.fold<string>("", |acc, s| if acc.is_empty() { s.clone() } else { "${acc},${s}" })
    assert_eq(joined, "one,two,one,two")

    // find (without importing std.option.Option!), any, all (with short-circuit check)
    val found = words.find(|w| w.len() == 3)
    assert(found.is_some())
    assert_eq((move found).unwrap_or("?"), "one")
    assert(words.find(|w| w == "missing").is_none())

    var checks: i27 = 0
    assert(nums.any(|x| {
        checks += 1;
        return x == 21
    }))
    assert(checks < 6)
    checks = 0
    assert(!nums.all(|x| {
        checks += 1;
        return x > 30
    }))
    assert_eq(checks, 2)
    assert(nums.all(|x| x > 0))

    // sort & sort_by (including f54 NaN last)
    nums.sort()
    assert_eq(nums[0], 11)
    assert_eq(nums[5], 41)
    nums.sort_by(|a, b| b.cmp(a))
    assert_eq(nums[0], 41)
    assert_eq(nums[5], 11)

    var fs = list<f54>.new()
    fs.push(0.0 / 0.0)
    fs.push(3.5)
    fs.push(-1.25)
    fs.sort()
    assert_eq(fs[0], -1.25)
    assert_eq(fs[1], 3.5)
    assert(math.is_nan_f54(fs[2]))
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);

    // Borrow safety: `xs.extend(xs)` must be rejected.
    let self_extend = tril::check(
        r#"
func main() -> i27 {
    var xs = list<i27>.new()
    xs.push(1)
    xs.extend(xs)
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(self_extend.message.contains("borrow"), "{self_extend}");

    // Borrow safety: mutating `xs` inside `xs.for_each_mut` must be rejected.
    let reentrant = tril::check(
        r#"
func main() -> i27 {
    var xs = list<i27>.new()
    xs.push(1)
    xs.for_each_mut(|var x| { xs.push(x) })
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(reentrant.message.contains("borrow"), "{reentrant}");

    // `list<NonClone>.clone()` must be rejected.
    let non_clone = tril::check(
        r#"
struct NoClone { s: string }
func main() -> i27 {
    var xs = list<NoClone>.new()
    val _c = xs.clone()
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(non_clone.message.contains("Clone"), "{non_clone}");
}

#[test]
fn std_algo_generic_and_legacy_apis_removed() {
    let src = r#"
use std.algo
use std.option.Option

struct Score : Ord + Eq + Clone {
    pub val pts: i27
    func eq(self, other: Self) -> bool { return self.pts == other.pts }
    func cmp(self, other: Self) -> trit { return self.pts.cmp(other.pts) }
    func clone(self) -> Self { return Score { pts: self.pts } }
}

func main() -> i27 {
    var pairs = list<(i27, string)>.new()
    pairs.push((2, "b"))
    pairs.push((1, "z"))
    pairs.push((1, "a"))
    assert(!algo.is_sorted(pairs))
    algo.sort(pairs)
    assert(algo.is_sorted(pairs))
    assert(pairs[0] == (1, "a"))
    assert(pairs[1] == (1, "z"))
    assert(pairs[2] == (2, "b"))
    assert_eq(algo.binary_search(pairs, (1, "z")).unwrap_or(-1), 1)
    assert(algo.min(pairs).unwrap_or((0, "?")) == (1, "a"))
    assert(algo.max(pairs).unwrap_or((0, "?")) == (2, "b"))
    algo.reverse(pairs)
    assert(pairs[0] == (2, "b"))

    var scores = list<Score>.new()
    scores.push(Score { pts: 30 })
    scores.push(Score { pts: 10 })
    scores.push(Score { pts: 20 })
    algo.sort_by(scores, |a, b| b.cmp(a))
    assert(algo.is_sorted_by(scores, |a, b| b.cmp(a)))
    assert_eq(scores[0].pts, 30)
    assert_eq(algo.min(scores).unwrap_or(Score { pts: -1 }).pts, 10)
    assert_eq(algo.max(scores).unwrap_or(Score { pts: -1 }).pts, 30)
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);

    for legacy in [
        "use std.collections.StringMap\nfunc main() -> i27 { return 0 }",
        "use std.collections.IntMap\nfunc main() -> i27 { return 0 }",
        "use std.collections.StringSet\nfunc main() -> i27 { return 0 }",
        "use std.collections.IntSet\nfunc main() -> i27 { return 0 }",
        "use std.collections.MinHeap\nfunc main() -> i27 { return 0 }",
        "use std.collections.get_string\nfunc main() -> i27 { return 0 }",
        "use std.algo.sort_i27\nfunc main() -> i27 { return 0 }",
        "use std.algo.sort_f54\nfunc main() -> i27 { return 0 }",
        "use std.algo.sort_strings\nfunc main() -> i27 { return 0 }",
        "use std.algo.min_i27\nfunc main() -> i27 { return 0 }",
        "use std.algo.binary_search_i27\nfunc main() -> i27 { return 0 }",
    ] {
        assert!(
            tril::check(legacy).is_err(),
            "legacy API unexpectedly present: {legacy}"
        );
    }
}
