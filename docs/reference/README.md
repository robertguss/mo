# Mo Language Reference, v0.9.5

**Version 0.1, approved on 12 October 2026.** This is core Mo, the language that later
versions build services, live upgrades and approved intent on. It is written to
be read in full, by people and by agents, before writing Mo.

Every rule has an example, and every code example parses with Mo's executable
grammar (`grammar/` in this repository). "An error" below means the compiler
rejects the program. "Stops" means a running program has hit a bug and ends
with a report (section 13.2).

## 1. A first program

```mo
## Prints each word given on the command line, in capitals.
module Shout

fn main(args: Args, console: Console)
  for word in args.list
    console.print(word.ascii_uppercase)
  end
end
```

- A file is one module, named on its first line of code. `##` comments
  describing it may come before.
- `main` lists the capabilities the program needs: here its arguments and the
  console. They are its whole authority. It can't touch files, the network or
  the clock, because it wasn't handed them (section 11).
- Blocks open with a keyword and close with `end`. Indentation carries no
  meaning; `mo format` lays code out with two spaces per level, in lines of at
  most 100 columns.

## 2. Source text

### 2.1 Files

A program is a tree of modules under one root folder. The module
`Shop.OrderBook` lives in `shop/order-book.mo`: each part of its name becomes a
lowercase folder or file name, with hyphens between words. A word starts at a
capital letter that follows a lowercase letter or a digit, and at the last
capital of a run that a lowercase letter follows, so `XMLReader` lives in
`xml-reader.mo`, `HTTP2Server` in `http2-server.mo` and `Unicode16Tool` in
`unicode16-tool.mo`.

Source is UTF-8. Characters that change how text looks without being seen are
an error anywhere, even in text and comments: direction overrides, zero-width
characters, and control characters other than tab and line breaks. In text,
write them as escapes, such as `"\u{200B}"`.

### 2.2 Comments

`#` starts a comment that runs to the end of the line. `##` documents the
declaration below it, or the module when it comes before `module`. `mo format`
lines up the comments at the ends of consecutive lines in one column, two
spaces after the longest line's code.

<!-- mo-example: fragment -->
```mo
## The price of an order, with tax.
fn total(order: Order) : Decimal
  order.subtotal + order.tax  # the tax is already rounded
end
```

### 2.3 Names

- Values, functions, fields and parameters are snake_case: lowercase ASCII
  letters, digits and `_`, starting with a letter, or with `_` for a name that
  is unused on purpose.
- Types, the cases of choice types, and modules are CapCase: `OrderBook`,
  `NotFound`.
- A type parameter is a single capital letter: `T`, `K`, `V`.
- A name ending in `?` is a yes-or-no answer: a `Bool`, or a function that
  returns one, such as `empty?` or `paid?`.
- `_` alone means "ignored", and a name starting with `_`, such as `_reason`,
  is unused on purpose.

Names are ASCII; text and comments may use any Unicode. These words are
reserved:

```text
actor allows and api assert break case continue else end enum examples expose
false fn for forbids if implies in is module not or promise return
stop struct test true try use var where while with
```

The actor and API clause words `durable`, `state`,
`calls`, `every`, `mcp`, `tool`, `port`, `cors`, `sqlite`, `static`, `auth`,
`via`, `job`, `wrap`, `scope`, `status`, `get`, `post`, `put`, `patch`,
`delete`, `from` and `on` remain ordinary identifiers outside their clause
positions (sections 11.5, 11.6 and 11.7). `service` is an ordinary identifier.

### 2.4 Lines

A line break ends a statement; there are no semicolons. A statement continues
on the next line when its line ends with an opening bracket, a comma, `.`, `=`
or a binary operator, or when the next line starts with a closing bracket, `.`,
`where` or a binary operator other than `-`. A statement also runs on through
any block it opens, such as a `case` or an anonymous function written on
several lines, to that block's `end`.

<!-- mo-example: fragment -->
```mo
order = Order(
  id: 7,
  lines: [],
  paid?: false
)
names = customers
  .filter(fn(c) c.active? end)
  .map(fn(c) c.name end)
ready = stocked and
  priced
```

These show where a statement may break. `mo format` chooses the breaks itself:
a statement that fits in 100 columns goes on one line, so it would join each of
these, and a longer one is broken at its outermost brackets, dots or operators
first. It counts columns as `Unicode16.display_width` does (section 14), turns
any run of blank lines between statements into one, and writes no trailing
commas.

## 3. Values and types

| Type | Values | Section |
| --- | --- | --- |
| `Bool` | `true` and `false` | 3.1 |
| `Int`, `BigInt`, `Byte` | whole numbers | 3.2 |
| `Decimal`, `Float` | fractions | 3.3 |
| `Text`, `Char`, `Bytes` | Unicode text, one character, binary data | 3.4 |
| `Unit` | just `Unit`, what a function that returns nothing returns | 3.5 |
| `(A, B)` | tuples | 3.6 |
| `List(T)`, `Map(K, V)`, `Set(T)` | collections | 3.7, 3.8 |
| `Range` | whole numbers from `a` up to `b`, written `a..b` | 7.5 |
| `Time`, `Duration` | instants and lengths of time | 3.9 |
| records and choice types | declared with `struct` and `enum` | 4 |
| `fn(A) : B` | functions | 5.6 |
| `Option(T)`, `Result(T, E)` | maybe-missing values, and success or failure | 8 |
| capabilities | `Console`, `Files` and the others | 11 |

All values are immutable. A `var` (section 6.2) changes which value a name
holds, never a value someone else holds. Mo never converts between types
silently: a conversion is a function call, and one that could fail returns an
`Option`. Conversions that round, such as `to_float` and `to_fixed`, say how
they round. Comparing or combining values of different types is an error.

### 3.1 Bool

`and` and `or` evaluate their right side only when they need it, and `not`
negates. A condition must be a `Bool`: no numbers, texts or lists stand in for
one.

<!-- mo-example: fragment -->
```mo
ready = in_stock and not on_hold
if order.lines.empty?
  console.print("nothing to ship")
end
```

`a implies b` means `not a or b`. It reads best in promises (section 12.2).

### 3.2 Whole numbers

`Int` is a 64-bit signed whole number, and the type of counts, sizes and
positions. Literals may put `_` between digits, and may be hexadecimal or
binary:

```mo
population = 8_100_000_000
mask = 0xFF
flags = 0b1010
```

`+`, `-`, `*`, `/` and `%` take two numbers of the same type. `/` rounds toward
zero, and `%` gives the remainder with the sign of the left side: `-7 / 2` is
`-3`, and `-7 % 2` is `-1`. `a.floor_div(b)` and `a.floor_mod(b)` round toward
negative infinity instead.

Overflow, and dividing by zero, are bugs: the program stops. Code that expects
a result might not fit says what it wants instead:

<!-- mo-example: fragment -->
```mo
fits = a.checked_add(b)            # an Option(Int): None if it doesn't fit
hash = h.wrapping_mul(31)          # wraps around
capped = level.saturating_add(10)  # caps at the largest Int
```

`BigInt` holds whole numbers of any size, with the same arithmetic: `n.to_big`
converts to one, and `big.to_int` returns `None` when the value doesn't fit. `Byte` holds 0 to 255,
for binary data, written as decimal or hex integers or byte literals (`b'a'`, `b'\n'`, `b'\r'`, `b'\t'`, `b'\\'`, `b'\''`, `b'\0'`, `b'\xFF'`, usable in expressions and `case` patterns); `n.to_byte` returns an `Option(Byte)`. `Byte` has no
arithmetic (section 9.2): convert it with `to_int` first.

### 3.3 Decimal and Float

A literal with a decimal point, such as `19.99`, is a `Decimal`: an exact
fraction with 18 decimal places, up to about ±1.7 × 10²⁰. Decimal arithmetic is
exact while results fit in 18 places, so `0.1 + 0.2 == 0.3`. A result that
needs more places, such as `1.00 / 3`, is rounded to the nearest 18th place,
with an exact tie rounded to the even digit. Overflow and dividing by zero stop
the program, as with `Int`, and `%` gives the remainder with the sign of the
left side, as it does for `Int`. A decimal's text form is its shortest exact
spelling: `15.5`, `3`, `0.001`.

`Float` is a 64-bit IEEE 754 binary floating-point number, for science and
graphics. A literal with a decimal exponent (`1e-6`, `6.022e23`, `1_000.5E+3`) is
always a `Float`. Other number literals take the type their context needs: in `x * 0.5`, with
`x` a `Float`, `0.5` is a `Float`, and in `price * 2`, with `price` a
`Decimal`, `2` is a `Decimal`. A literal with nothing to decide its type is an
`Int`, or a `Decimal` if it has a decimal point without an exponent. Dividing an `Int` by an `Int`
gives an `Int`, so convert first to get a fraction:
`total.to_decimal / count.to_decimal`. Converting is explicit:

<!-- mo-example: fragment -->
```mo
share = cents.to_decimal / 100  # Int to Decimal
ratio = share.to_float          # Decimal to Float, rounded to the nearest float
back = ratio.to_decimal         # an Option: a float may be infinite or not a number
rounded = share.round(2)        # 2 places, ties away from zero, as people round by hand
label = rounded.to_fixed(2)     # the text "0.10": exactly 2 places, rounded as round does
```

### 3.4 Text, Char and Bytes

`Text` is Unicode text. It is stored as UTF-8 and is always valid. Text is
written in double quotes, with the escapes `\n`, `\t`, `\r`, `\\`, `\"`, `\'`,
`\#` and `\u{1F600}` (a character by its hexadecimal code). `#{...}` inside text
inserts the text form of any value that has one (section 9.2), and may hold any
expression, even one with text in it, as in `"#{name or "you"}"`. Lines inside
`#{...}` break as they do elsewhere (section 2.4), with `#{` and its `}` as
brackets, so a `case` may run over several lines there:

<!-- mo-example: fragment -->
```mo
greeting = "Hello, #{name}! You have #{count} new messages."
literal = "write \#{name} to insert a name"
label = "#{count} #{case count
  1: "item"
  _: "items"
end}"
```

Text on several lines starts with `"""` at the end of a line and ends with
`"""` first on a line, after its indentation; code may go on after it on that
line, as in `""")`. It holds the lines between them, without the line break
before the closing `"""`, which sets the indentation every line drops:

```mo
usage = """
  Usage: report [--json] FILE
  Prints a summary of FILE.
  """
```

A `Char` is one Unicode character (a code point), in single quotes: `'a'`,
`'\n'`, `'é'`.

Text has no single "length". `text.byte_count` counts UTF-8 bytes, instantly;
`text.char_count` counts characters, reading the text. There is no `text[i]`:
use whole-text operations such as `split`, `lines`, `trim`, `starts_with?` and
`replace`, or walk `text.chars`. Two texts are equal when their bytes are
equal, and texts sort by character code. Mo never normalizes text silently.
The `Unicode16` module (section 14) normalizes text, splits it into
user-perceived characters, and converts case beyond ASCII.

`Bytes` is binary data. `text.bytes` always succeeds; `bytes.decode_utf8`
returns `None` when the bytes aren't valid UTF-8. `bytes.slice(from, to)` cuts
a part out, `Bytes.join(parts)` puts parts together, and `Bytes.empty`,
`Bytes.zeroed`, `Bytes.from_list`, `to_list`, and the big-endian integer helpers
pack and unpack binary formats (section 14).

### 3.5 Unit

`Unit` is the type with one value, also written `Unit`. A function with no
result type returns it. `Result(Unit, E)` is the result of an action that can
fail but has nothing to return.

### 3.6 Tuples

A tuple groups two or more values: `(3, "three")` has type `(Int, Text)`.
`pair.0` and `pair.1` read its parts, and a pattern takes it apart:

<!-- mo-example: fragment -->
```mo
(low, high) = bounds(readings)
spread = high - low
```

### 3.7 Lists

`List(T)` is Mo's sequence: `[1, 2, 3]`, or `[]` when empty. Every element has
the same type. Reading by position returns an `Option`, because the position
may be past the end:

<!-- mo-example: fragment -->
```mo
first = items.first       # an Option
third = items.get(2)      # positions start at 0
longer = items.append(4)  # a new list; items itself is unchanged
```

Functions that "change" a list return a new one, so `items.append(4)` on a line
of its own is an error: the new list is unused. With a `var`, write
`items = items.append(4)`. When the old list has no other holder, the new one
reuses its memory, so building a list in a loop costs what it would with a
mutable array (section 13.3).

### 3.8 Maps and sets

`Map(K, V)` maps keys to values: `{"apples": 3, "pears": 5}`, or `{}` when
empty. Keys are expressions, so `{fruit: 3}` uses the value of `fruit`. A
literal that gives the same key twice is an error when the compiler can see
it, as with two equal literals or the same name twice, and a bug when two keys
turn out equal as the program runs. `Set(T)` holds
distinct values: `Set.empty`, a constant, or `items.to_set`. Keys and set members need
equality and hashing, which most types have (section 9.2).

Maps and sets keep insertion order, also after removals: iterating visits keys
in the order they were added, setting an existing key keeps its place, and a
key removed and added again goes last. Two maps are equal when they hold the same entries, in any order.
Iterating a map gives `(key, value)` tuples.

<!-- mo-example: fragment -->
```mo
stock = {"apples": 3}
more = stock.set("pears", 5)
count = more.get("apples") or 0  # get returns an Option
for (fruit, n) in more
  console.print("#{fruit}: #{n}")
end
```

### 3.9 Time and Duration

A `Time` is an instant between the years 1 and 9999, read from a `Clock`
(section 11). A `Duration` is a length of time, made from an `Int`:
`5.seconds`, `200.milliseconds`, `3.minutes`, `2.hours`, `7.days`. Each unit also
accepts its singular spelling: `second`, `millisecond`, `minute`, `hour`, `day`.
Either spelling works with any `Int`, including qualified calls and function
values such as `Int.minute`. Both times and durations count
whole microseconds. Subtracting two times gives a `Duration`, and never
overflows; adding a `Duration` to a `Time`, or subtracting one from it, gives
a `Time`; durations add, subtract and multiply by an `Int`. A time outside the
years 1 to 9999 is a bug, so `time.checked_add(duration)` returns an `Option`,
`None` outside them, for code that can't rule it out; a negative duration goes
back in time. Times and durations compare with `<` and the other comparisons.

`mo format` writes a singular unit on a direct integer-literal receiver whose
value is 1, including hexadecimal and binary literals, and a plural unit on
other integer literals. It leaves other receivers and qualified function names
as written: `n.minute`, `record.seconds`, `(1).minutes`, `(-1).second`, and
`Int.minute`. In `-1.seconds`, the receiver is the literal 1, so it writes
`-1.second`. The formatter uses syntax, not types; this boundary avoids renaming
unrelated fields or functions.

<!-- mo-example: fragment -->
```mo
expires = now + 30.minutes
an_hour_ago = now - 1.hour
late? = now - order.placed > 2.days
```

## 4. Records and choice types

### 4.1 Records

A `struct` declares a record type: named fields, each with a type. A record is
built by naming every field, in any order, and its fields are read with `.`:

```mo
struct Point
  x: Decimal
  y: Decimal
end

origin = Point(x: 0, y: 0)
sum = origin.x + origin.y
```

When a record is built, its fields are computed in the order they are written
there, whatever their order in the declaration. A field may add `as "wire_name"`
(a non-empty plain text literal unique within the `struct`) to rename its JSON
key and `Sqlite.decode` column name while keeping Mo's `snake_case` field name.
There are no optional fields; a field that may be missing has an `Option` type.
Records have no methods: functions in the record's module work on it (section 5.4).

`record with { field: value, ... }` builds a record that is the same except
for the named fields. It is still a construction of the whole record: the
fields are computed in the order they are written, every other field keeps its
value, and when the old record has no other holder the new one reuses its
memory.

<!-- mo-example: fragment -->
```mo
moved = point with { x: point.x + dx, y: point.y + dy }
renamed = user with { name: "ana" }
```

### 4.2 Choice types

An `enum` declares a choice type: each value is exactly one of its cases. A
case carries no data, one unnamed value, or named fields:

```mo
enum Shape
  Dot
  Circle(Decimal)
  Rectangle(width: Decimal, height: Decimal)
end

fn area(shape: Shape) : Decimal
  case shape
    Dot: 0
    Circle(r): 3.14159 * r * r
    Rectangle(width: w, height: h): w * h
  end
end
```

A case is built like a record, by naming its fields, or from its one unnamed
value: `Circle(2.5)`. A case or named case field may add `as "wire_name"` (a
non-empty plain text literal unique among that enum's case wire names or that
case's field wire names) to override its JSON serialization and decoding key. Types may be generic and recursive:

```mo
enum Tree(T)
  Leaf
  Node(left: Tree(T), value: T, right: Tree(T))
end
```

A module's cases share one name space: no two of its enums have a case of the
same name, and no case reuses the name of a type or case that is always in
scope, such as `Set`, `None` or `Error`. `Option` and `Result` are ordinary choice types (8.4).

## 5. Functions

### 5.1 Definitions

```mo
fn shipping(weight: Decimal, express?: Bool) : Decimal
  base = 4.50 + weight * 0.75
  if express?: base * 2 else: base
end
```

A signature gives every parameter's type and the result's type; a function
with no result type returns `Unit`. Inside a body, types are inferred from all
their uses in it. A body is a sequence of statements, and its value is the
value of its last line. `return`
leaves early. A trailing `if`, a guard, is allowed only on the three early
exits: `return`, `break` and `continue`.

```mo
fn discount(total: Decimal, member?: Bool) : Decimal
  return 0 if not member?
  return total * 0.10 if total > 100
  total * 0.05
end
```

Functions are declared at the top level of a module. There are no default or
optional parameters. Two functions in a module share a name only when their
first parameters are different types declared in that module, so both `Order`
and `OrderLine` can have a `total`; a call picks the one whose first parameter
matches.

### 5.2 Calls

Arguments are passed by position: `shipping(2.5, false)`. Only records and
cases are built with named fields. A function with no parameters is called
with empty parentheses: `defaults()`.

### 5.3 Recursion

Functions may call themselves and each other. A call in tail position, the last
thing a function does, takes the caller's place on the stack instead of adding
to it, so a recursive loop can run as long as it needs to:

```mo
fn sum_to(n: Int, total: Int) : Int
  if n == 0: total else: sum_to(n - 1, total + n)
end
```

### 5.4 Dot calls

`x.f(a, b)` calls `f(x, a, b)`, and `x.f`, with no other arguments, calls
`f(x)`: write `x.f`, not `x.f()`. Mo looks for `f` first in the module that declares the type of `x`, then
among the names in scope. Chains read left to right: `text.trim.lines.size`.

<!-- mo-example: fragment -->
```mo
words = sentence.split(" ")  # Text's split
loud = shout(words)          # a function in this module
same = words.shout           # the same call
```

Where a record's field and a function share a name, `x.name` is the field
where the field is visible, and the function elsewhere (section 10.2). When the
field holds a function, `x.name(a)` calls it with `a`.

`T.to_text(x)` is `x.to_text`, and `T.compare(a, b)` is `a.compare(b)`, for
any type with `Text` or `Order` (section 9.2), including one that has it
automatically. `T` is the type, as in `Text.compare(a, b)` or
`Option.to_text(found)`, a type parameter, or the module that declares the
type: `Shapes.to_text(shape)` takes any type `Shapes` declares. Without
arguments they are function values, as in `shapes.map(Shape.to_text)`.

### 5.5 Generic functions

A generic function either lists its type parameters explicitly in brackets right after its name (single letters or capitalized names like `fn pair[Key, Val](...)`), or omits the brackets to quantify single capital letters in left-to-right first-mention declaration order across parameters and return type. When brackets are given, only the listed names are type parameters, and `where` asks for abilities separated by `+` or commas (section 9):

```mo
fn largest(items: List(T)) : Option(T) where T: Order
  items.sort.last
end
```

A generic function can't call itself, directly or through other functions,
with a type parameter standing for a bigger type built from that parameter. If
`depth(t: Tree(T))` leads to a call of `depth` on a `Tree(List(T))`, `T` stands
for `List(T)` there, and that is an error. Calling `depth` on a node's `left`,
another `Tree(T)`, is fine. Each type a generic function is used with gets its
own copy of the function, and such a call would need copies without end: for
`Tree(List(T))`, `Tree(List(List(T)))`, and so on.

When a generic function's type parameters aren't decided by its arguments,
supply them in brackets before the call, in declaration order:
`Json.decode[User](text)` or `Json.schema[User]()`.

### 5.6 Functions as values

A named function is a value: `prices.map(with_tax)`. An anonymous function is
written `fn(x) ... end`, on one line or several, and its parameter types are
inferred. A function type is written like a signature: `fn(Decimal) : Decimal`,
or `fn(Text)` for one that returns `Unit`.

<!-- mo-example: fragment -->
```mo
taxed = prices.map(fn(p) p * 1.2 end)
labels = orders.map(fn(order)
  status = if order.paid?: "paid" else: "due"
  "#{order.id}: #{status}"
end)
```

An anonymous function can read names in scope where it is made and can declare
and assign its own local `var` bindings, but it can't assign a `var` from an
enclosing function. It can capture a capability only when passed inline directly
into a non-escaping parameter of a call (such as `List.map` or
`Sqlite.transaction`), never when bound to a name, stored in data, or returned
(section 11.4); an escaping closure still can do only what its parameters allow.

An anonymous function may read a `var` from the function around it only if
nothing assigns that `var` after the anonymous function is made, including in
a later round of a loop around it. Reading any other `var` is an error, since
it would be unclear whether the function sees the value it was made with or a
later one. Copy the value into a name first, and read the name:

<!-- mo-example: fragment -->
```mo
var count = 0
current = count
show = fn() "#{current}" end  # fn() "#{count}" end would be an error
count += 1
console.print(show())  # prints 0
```

To use a later value, make the function after the last assignment, or pass
the value as a parameter.

`return` and `try` inside an anonymous function leave that anonymous function,
not the function around it.

## 6. Names, bindings and variables

### 6.1 Bindings

`name = value` binds a name once. A name is visible from its binding to the end
of its block: a function's or a test's body, a branch of an `if`, an arm of a
`case`, a loop's body, or an anonymous function's body.

Within a function or a test a name means one thing. While a local name, a parameter or
a bound name, is visible it can't be bound again, even in an inner block or an
anonymous function's parameters. So `line = line.trim` is an error: write
`trimmed = line.trim`, or use a `var`. Separate blocks, such as two arms of a
`case`, may use the same name. A function also can't refer to one of its
module's functions or constants by a name it uses for a local:
`fn open(owner: Text)` is fine in a module with an `owner` function, as long
as `open` doesn't call `owner(...)`.

Unused names, parameters and imports are errors, and so is a result that isn't
`Unit` and isn't used. A name starting with `_` is unused on purpose, `_ = value`
discards a non-`Result` value (an unhandled `Result` is still an error,
section 8.3), and `for _ in 0..3` repeats without a name.

<!-- mo-example: fragment -->
```mo
subtotal = order.lines.map(fn(line) line.price end).sum
tax = subtotal * 0.2
```

### 6.2 Variables

`var name = value` declares a name that can be assigned again within the
function or anonymous function that declares it. The value's type may be
written out, as in `var counts: Map(Text, Int) = {}`: useful when the value is
empty, and a check that the value is what was meant when it isn't. Assigning
to a field, or to a field of a field, builds a new record with that field
changed:

<!-- mo-example: fragment -->
```mo
var cart = Cart(owner: "ana", items: [], total: 0)
cart.items = cart.items.append(item)
cart.total += item.price
```

`+=` and `-=` add to and subtract from a `var` or its fields; `mo format`
writes `x = x + y` as `x += y`. Assignment never changes a value anyone else
holds: whoever holds the old cart still sees the old cart. When the `var` is its
value's only holder, the new value reuses its memory.

No parameter is passed by reference: a function returns a new value, and its
caller assigns it.

## 7. Control flow and patterns

### 7.1 if

`if` runs a block when its condition is true, with optional `else if` and
`else` blocks. With an `else`, an `if` has a value: the value of the block that
ran. A block `if` stands on a line of its own or after `=`.

<!-- mo-example: fragment -->
```mo
if temperature > 30
  console.print("hot")
else if temperature < 5
  console.print("cold")
else
  console.print("mild")
end

grade = if score >= 90
  "A"
else
  "B"
end
```

A value that fits on one line uses the one-line form, which always has an
`else` and may chain:

<!-- mo-example: fragment -->
```mo
unit = if count == 1: "item" else: "items"
sign = if n < 0: "negative" else if n == 0: "zero" else: "positive"
```

### 7.2 case

`case` compares a value with patterns, top to bottom, and runs the first arm
that matches. An arm is `Pattern: statement` on one line, or `Pattern:` followed
by lines that run until the next arm or `end`. The value of a `case` is the
value of the arm that ran.

<!-- mo-example: fragment -->
```mo
message = case outcome
  Ok(order): "placed order #{order.id}"
  Error(UnknownItem(name: n)): "no such item: #{n}"
  Error(BadQuantity(problem)):
    detail = describe(problem)
    "bad quantity: #{detail}"
end
```

The arms must cover every possible value; if they don't, the error lists what's
missing. When the value is a choice type, a pattern arm can't be a bare
catch-all, `_` or a name: list the cases, or write an explicit final `else:`
arm (`else: expr` or a multi-line `else:` block) when remaining cases share one
fallback; `else:` must be the last arm and must not be redundant. Inside a
pattern, `_` and names may stand for anything, as in `Error(_)`. Arms with
the same body share a line, as in `Saturday | Sunday: "weekend"`, and an arm
may have a guard, as in `Some(n) if n > 10: "many"`.

### 7.3 Patterns

| Pattern | Matches |
| --- | --- |
| `_` | anything, and ignores it |
| `name` | anything, and binds it to `name` |
| `42`, `-1`, `2.5`, `"GET"`, `'x'`, `true` | that literal value |
| `None`, `Some(p)`, `Circle(p)` | that case, with its value matching `p` |
| `Rectangle(width: p, height: q)` | that case or record, with the named fields matching; fields not named are ignored |
| `(p, q)` | a tuple |
| `[]`, `[p, q]`, `[first, ..rest]`, `[first, .._]` | an empty list, a list of exactly two, and a list of at least one, with or without a name for the rest |

A case with named fields is matched by naming them, even when it has only
one: `NotFound(path: p)`, or `NotFound(path: _)` to ignore the path. The form
`Circle(p)` is only for a case's one unnamed value. When the fields a case or
record carries don't matter, a trailing `..` ignores them without naming each
one: `Some(..)` matches any `Some`, `Rectangle(..)` any `Rectangle`, and
`Rectangle(width: w, ..)` binds the width alone. A case with no fields, such
as `None`, is matched without parentheses, so `None(..)` is an error.

### 7.4 is

`value is Pattern` tests a pattern, giving a `Bool`. The names the pattern
binds are visible where the test is known to be true: in the block of the `if`
or `while` it guards, after `and` in the same condition, after `implies`, and
after an `assert`.

<!-- mo-example: fragment -->
```mo
if reply is Ok(body) and not body.empty?
  console.print(body)
end
while console.read_line is Some(line)
  console.print(line.ascii_uppercase)
end
```

### 7.5 Loops

`for` runs a block for each element of a list, set, map or range, and `while`
runs a block while a condition is true. `break` leaves the loop, and `continue`
starts its next round. A range `a..b` counts from `a` up to, but not including,
`b`.

```mo
var total = 0
for i in 0..10
  continue if i % 2 == 0
  total += i
end

var remaining = 100
var halvings = 0
while remaining > 1
  remaining = remaining / 2
  halvings += 1
end
```

## 8. Failures and missing values

Mo has no null and no exceptions. A value that may be missing is an `Option`; a
function that can fail returns a `Result`; and a bug stops the program
(section 13.2). Both are ordinary choice types:

<!-- mo-example: fragment -->
```mo
enum Option(T)
  None
  Some(T)
end

enum Result(T, E)
  Ok(T)
  Error(E)
end
```

### 8.1 Options

`x or default` gives the value inside a `Some`, or the default for `None`, and
computes `default` only for `None`. `x.or_fail(e)` turns `None` into
`Error(e)`; it is a function, so `e` is computed even when `x` is a `Some`.
When `None` means the function can't go on, `x or return`, `x or break` and
`x or continue` leave the function, loop or loop round for the missing case;
`return` may carry a value, as in `x or return Error(...)`. Like the defaults,
these sit at the end of the expression, one to an expression:

<!-- mo-example: fragment -->
```mo
fn total(xs: List(Option(Int))) : Result(Int, Empty)
  var sum = 0
  for x in xs
    sum += x or continue
  end
  Ok(sum)
end
```

`case` and `is` handle both cases:

<!-- mo-example: fragment -->
```mo
city = address.city or "unknown"
case users.get(id)
  Some(user): console.print(user.name)
  None: console.print("no user #{id}")
end
```

### 8.2 Results and declared failures

A function that can fail declares its failures as a choice type, and returns a
`Result`:

```mo
enum QuantityError
  Empty
  NotANumber(text: Text)
  Negative(value: Int)
end

fn parse_quantity(text: Text) : Result(Int, QuantityError)
  trimmed = text.trim
  return Error(Empty) if trimmed.empty?
  case trimmed.to_int
    Some(n) if n < 0: Error(Negative(value: n))
    Some(n): Ok(n)
    None: Error(NotANumber(text: trimmed))
  end
end
```

`result or return Error(...)` takes the value out of an `Ok`, or returns a
failure for the `Error` it found: like `try` with the failure named, when the
`Error` can't become the function's own failure type (section 8.3). After
`or return`, `or break` or `or continue`, the `Result` is handled.

### 8.3 Passing failures upward: try

`try expr` takes the value out of an `Ok`, or returns the `Error` from the
function it is in. It works on a `Result` in a function that returns a
`Result`, and on an `Option` in a function that returns an `Option`. In a
function that returns neither, such as `main : Int` or a test, handle the
failure with `case`. When the failure types differ, `try` wraps the failure if
the function's failure type has exactly one case that holds it as its unnamed
value, as `BadQuantity(QuantityError)` does:

<!-- mo-example: fragment -->
```mo
enum OrderError
  BadQuantity(QuantityError)
  UnknownItem(name: Text)
end

fn parse_line(line: Text, catalog: Map(Text, Item)) : Result(OrderLine, OrderError)
  parts = line.split(",")
  name = try parts.get(0).or_fail(UnknownItem(name: line))
  quantity = try parse_quantity(parts.get(1) or "")  # a QuantityError becomes BadQuantity(...)
  item = try catalog.get(name).or_fail(UnknownItem(name: name))
  Ok(OrderLine(item: item, quantity: quantity))
end
```

With no such case, or more than one, `try` is an error that says which case to
add. Ignoring a `Result` is an error too: every failure is passed upward or
handled.

### 8.4 Can't happen

There is no "unwrap". Where a failure truly can't happen, the code says why,
with `stop`:

<!-- mo-example: fragment -->
```mo
rate = case rates.get(currency)
  Some(r): r
  None: stop "every currency was checked against the rate table at startup"
end
```

Reaching a `stop` is a bug: the program stops and reports the reason. Its
operand may be any `Text` expression (fixed text, interpolated text, or a
computed expression). A `stop` fits wherever a
value is expected, because control never comes back from it. So does a block
or arm that ends in `return`: it leaves the function instead of giving a
value.

## 9. Generics and abilities

### 9.1 Generic types

`List(T)`, `Map(K, V)` and your own types take type parameters (single letters or capitalized names like `Key`, `Val`):

```mo
struct Page(T)
  items: List(T)
  number: Int
end
```

A generic type can't hold itself at a bigger type built from its parameter, as
a `Tree(T)` with a field `children: List(Tree(List(T)))` would. Each type a
generic type is used with becomes a type of its own, and that one would need
types without end, as such a call would for a generic function (section 5.5).
`children: List(Tree(T))` is fine.

### 9.2 The six abilities

An ability is something a type can do. There are six, all built in:

| Ability | What it gives | Customized with |
| --- | --- | --- |
| `Equal` | `==` and `!=` | nothing: values are equal when their fields are |
| `Hash` | use as a map key or a set member | nothing: always structural |
| `Order` | `<`, `<=`, `>`, `>=`, `sort`, `min` and `max` | `fn compare(a: T, b: T) : Ordering` |
| `Text` | a text form, for `#{...}` and printing | `fn to_text(x: T) : Text` |
| `Number` | `+`, `-`, `*`, `/`, `%` and `sum` | nothing: only `Int`, `BigInt`, `Decimal` and `Float` have it; times and durations also add and subtract (3.9) |
| `Json` | `to_json`, `Json.encode`, `Json.decode[T]` and `Json.schema[T]` | `fn to_json(x: T) : Json` and `fn from_json(j: Json) : Result(T, Text)` |

<!-- mo-example: fragment -->
```mo
enum Ordering
  Less
  Equal
  Greater
end
```

A type with `Hash` or `Order` also has `Equal`. Ability names appear only after
`where`, so they don't clash with other names. Records and choice types get
`Equal`, `Hash`, `Order` and `Text` automatically whenever all their fields
have them. Equality compares field by field; maps compare their entries, and
sets their elements, in any order. Order compares fields in the order they are declared, and
cases in the order they are declared. Functions have no abilities. Among capabilities, only `MonitorRef` and
`ProcessId` have abilities (section 11.4). The built-in types have these:

| Type | `Equal` | `Hash` | `Order` | `Text` | `Number` |
| --- | --- | --- | --- | --- | --- |
| `Bool` | yes | yes | `false` first | yes | no |
| `Int`, `BigInt`, `Decimal` | yes | yes | yes | yes | yes |
| `Byte` | yes | yes | yes | yes | no |
| `Float` | IEEE: "not a number" equals nothing | no | yes, with "not a number" last | yes | yes |
| `Text`, `Char` | yes | yes | by character code | yes | no |
| `Bytes` | yes | yes | byte by byte | no | no |
| `Unit` | yes | yes | yes | yes | no |
| `Time`, `Duration` | yes | yes | yes | yes | no (but they add and subtract, 3.9) |
| `Range` | yes | yes | no | yes: `0..3` | no |
| tuples | when every part has it | same | same, part by part from the left | same | no |
| `List(T)` | when `T` has it | same | same, element by element; a list comes before any longer list that begins with it: `[1, 2] < [1, 2, 0]` | same | no |
| `Map(K, V)`, `Set(T)` | when their keys and values have it, comparing entries in any order | same | no | same | no |

`Option`, `Result` and `Ordering` are choice types, so their cases are ordered
as they are declared: `None`, `Some`; `Ok`, `Error`; `Less`, `Equal`,
`Greater`. `Float` follows IEEE rules: "not a number" equals nothing and sorts
last, and floats have no `Hash`, so they can't be map keys.

A value's text form looks like the code that builds it: `Point(x: 1.5, y: 2)`,
`Some(3)`, `[1, 2]`, `{"a": 1}`, `(1, true)`, `[1, 2].to_set`. A `Text` or
`Char` value's text form is itself; inside another value's, it is quoted and
escaped as in code. Numbers have their shortest spelling. A `Float` is written
in plain digits, as `1000` or `0.25`, unless its size is below 1e-6 or at
least 1e21, when it has an exponent, as `1e21` or `1.5e-7`. A whole float has
no `.0`, zero is `0` and negative zero `-0`, and a float that is not a number
is `nan`, the infinities `inf` and `-inf`. A `Bool` is `true`
or `false`, a `Time` is RFC 3339 text, and a `Duration` is in seconds, as
`1.5s`. `x.to_text` gives the text form of any value whose type has `Text`:
the same text as `"#{x}"`.

`x.compare(y)` compares two values whose type has `Order`, giving `Less`,
`Equal` or `Greater`.

A type customizes `Order` or `Text` with one ordinary function in its own
module, which applies wherever the type goes, exposed or not:

```mo
struct Money
  cents: Int
  currency: Text
end

fn to_text(money: Money) : Text
  "#{(money.cents.to_decimal / 100).to_fixed(2)} #{money.currency}"
end
```

Static user-defined abilities are declared at top level with `ability Name ... end`, listing pure `fn` signatures using `Self` for the conforming type (and exported with `expose Name`). A type `T` satisfies an ability `A` structurally when `T`'s declaring module (or `A`'s declaring module) defines pure top-level functions matching every method signature in `A`, and generic functions constrained with `where T: A` (or `Mod.A`) call methods either as `x.method(...)` or `A.method(x, ...)`, monomorphized statically with zero runtime dispatch.

<!-- mo-example: fragment -->
```mo
ability Summary
  fn summarize(x: Self) : Text
end

fn show[Item](x: Item) : Text where Item: Summary
  x.summarize
end
```

`Json` (with `use Json`) gives `x.to_json : Json`, `Json.encode(x)`,
`Json.encode_pretty(x)`, `Json.decode[T](input)` and
`Json.decode_strict[T](input)` (where `input` is `Text` or `Bytes`),
`Json.from_json[T](json)`, `Json.from_json_strict[T](json)` and
`Json.schema[T]()`. `Bool`, `Int`, `Byte`, `Float`, `Text`, `Char`, `Decimal`,
`BigInt`, `Bytes`, `Time`, `Unit`, `Json` and `JsonNumber` have `Json`; `Decimal` and
`BigInt` encode as exact JSON strings and decode from either `Json.String` or
`Json.Number`, `Bytes` encodes as unpadded `base64url` JSON strings (schema
`{"type": "string", "contentEncoding": "base64url"}`), `Time` as RFC 3339 text,
`Byte` as `0` to `255`, and `Unit` as `null`. `Range`, `Duration`, functions,
capabilities and maps whose keys aren't `Text` don't have `Json`. Tuples,
`List(T)`, `Set(T)`, `Map(Text, V)`, `Option(T)` (`None` is `null` in lists,
maps, tuples, and at top level), records and choice types have `Json` whenever all
their parts do and no two cases of a choice share an effective JSON wire name.

A record's JSON form is an object of its fields using each field's `as "wire_name"`
key (or its field name); a struct or named-case field of type `Option(T)` emits
its property only when `Some(v)` and omits the key when `None` (matching
`Json.schema[T]()`), while a missing optional key decodes as `None`. `decode`
and `from_json` ignore unknown object fields, and `decode_strict` and
`from_json_strict` reject an unknown field with
`Mismatch(path: path, message: message)` naming the dotted path. A choice case
with no fields is its wire name string (its `as "wire_name"` or `snake_case`
name, so `InProgress` is `"in_progress"`), a case with one unnamed value is
`{"case_wire_name": value}`, and a case with named fields is
`{"case_wire_name": {...}}`. A type customizes `Json` in its own module
with `fn to_json(x: T) : Json` and `fn from_json(value: Json) : Result(T, Text)`.

## 10. Modules

### 10.1 The header

A module starts with its name, then the `expose` line listing its public names,
then its `use` lines:

<!-- mo-example: fragment -->
```mo
## Orders: building, pricing and checking them.
module Shop.Orders
expose Order, OrderError(..), place, total
use Shop.Catalog
use Shop.Money{Money, add}
```

Everything not on the `expose` line is private to the module. Tests in the same
file see everything (section 12.3).

### 10.2 Hidden insides

`expose Order` exposes the type without its fields or cases. Outside the module
an `Order` can't be built, taken apart or have its fields read; it can only be
passed to the module's functions. `expose OrderError(..)` exposes the fields or
cases too. Hidden insides keep values valid: if `place` is the only way to get
an `Order`, every `Order` has passed `place`'s checks.

### 10.3 use

`use Shop.Catalog` lets this module write `Catalog.find(...)` and
`Catalog.Item`. `use Shop.Catalog as Cat` binds the module prefix locally under
the alias `Cat` (`Cat.find(...)`, `Cat.Item`). `use Shop.Money{Money, add}` also
brings those names in unqualified, and a choice type's exposed cases come with
it. If you combine a list and an alias, using a listed name does not count as
using the alias. `ApiTest` is reserved for API tests, not an import alias. A module may
declare a type with its own name, as the module `Account` declares `Account`:
`Account.open(...)` calls the module's function, and `Account` in a type is the
type. There are no wildcards. A clash between names or aliases is an error that suggests the
qualified form, and so is a cycle of modules that use each other. The
library's `Command`, `Crypto`, `Date`, `Http`, `Json` and `Unicode16` modules are used the same way. Every
library module reserves its name, so a program can't declare a module named
`Command`, `Crypto`, `Date`, `FileError`, `Files`, `Http`, `Json`, `List`, `Map`, `Option`, `ReadFiles`,
`Result`, `Set`, `Text`, `Time` or `Unicode16`. The built-in `Actor` and `Sqlite` modules also reserve their names. When a `mo.toml` manifest sits in
the entry module's folder or an ancestor folder (with `[package]` `name = "..."`
and optional `[dependencies]` entries `pkg = { path = "../dir" }` with optional
`src = "..."`), module names are scoped per package (`(PackageId, LocalName)`):
`use` resolves first in the built-in library, then inside the importing package's
own roots, and finally across that package's declared `[dependencies]`. In a
qualified import, the capitalized dependency key selects the package: `use PkgA.Utils`
looks for `Utils` inside `pkg-a`. Distinct packages can expose modules with the
same local name; bind them as distinct aliases, for example
`use PkgA.Utils as AUtils` and `use PkgB.Utils as BUtils`. Malformed manifests,
missing folders, dependency cycles, ambiguous imports and undeclared transitive
imports are E1110.
A module file belongs to the innermost package whose folder holds it, so a file inside a
dependency's folder is never read as the importing package's own.

A dependency entry may also carry `allow`, a list of capability type names (section 11):
`pkg = { path = "../dir", allow = ["Files", "Clock"] }`, or `allow = []` for none. It is a
ceiling on that package's own code. No binding or expression in the package's functions,
constants or actors may have a type that is a capability outside the list, or that holds one
in a field at any depth (E1111). So with `allow = []` the package's code cannot name, receive,
store or call a capability. `Files` covers `ReadFiles` and `Files.File`, `Network` covers
`Connection`, and `Sqlite` and `Command` cover `Sqlite.Database` and `Command.Process`; `ReadFiles` alone does not cover `Files.File`. `Processes` covers `Pid`, `Mailbox`, `MonitorRef` and `ProcessId`, and `HttpServer` covers `HttpServer.Listener`, `HttpServer.Exchange`, `HttpServer.BodyReader`, `HttpServer.BodyWriter`, `HttpServer.SseStream` and `HttpServer.WebSocket`. A package's examples and
tests are not held to the list. An entry without `allow` sets no ceiling. The entry program's
own `allow` for a package is final: no other package's `mo.toml` widens it, and two entries for
one package in the entry program's `mo.toml` allow only what both list. It holds for every file
in that package's folder, however another `mo.toml` names the folder or a folder inside it, and
for a fetched package with the same files under another `rev` or address. It does not follow
code that another package copies into its own folder. Otherwise a package's
own `mo.toml` cannot give its dependencies more than the package itself was allowed, and a
dependency that several packages declare may use what any of them grants. A name in `allow`
that is not a capability is an E1110. The ceiling does not cover three things: a package may
call a function it is handed and pass it a value of a type parameter, which it cannot itself
inspect; it may `stop` the program (8.4); and it may declare actors of its own (11.7), whose
state the runtime saves under `--data` when an actor is durable.

A dependency may instead name a git repository with either an exact revision or a strict
`X.Y.Z` semantic version: `pkg = { git = "https://host/owner/pkg", version = "1.2.0" }` or
`pkg = { git = "https://host/owner/pkg", rev = "v1.2.0" }`, with optional `subdir = "packages/..."`
to extract a single monorepo subfolder. `git` is an `https://`, `ssh://` or `file://` address,
`version` resolves tags `<subdir>/vX.Y.Z`, `<subdir>/X.Y.Z`, `vX.Y.Z` or `X.Y.Z`, and `rev` is a tag,
a branch or a full commit id; `src` and `allow` apply as they do to a path. `mo deps` runs
Go-style Minimal Version Selection (MVS), picking the highest requested version in each compatible
SemVer stream (one stream per major version, or per minor version before 1.0)
without floating to newer unrequested upstream tags, refusing incompatible streams
with E1110 unless explicitly aliased side-by-side in the root `mo.toml`, honoring root `path` and `rev`
overrides, unifying identical resolved dependencies so types match across diamonds, pruning stale
`.mo/deps/` entries, and recording `subdir`, `version` or `rev`, commit id and tree SHA-256 in `mo.lock`.
Checking and running a program never use the network. They read `.mo/deps/`, and a git dependency that
has not been fetched, or whose files differ from what `mo.lock` records, is an E1110.
`mo deps` reuses valid cached files without checking remote refs. When it must
fetch a locked dependency again, it refuses a moved ref or a checksum mismatch.
`mo deps --update` fetches again and writes `mo.lock` anew.
A path dependency declared by a fetched package must stay inside that package's folder,
and `mo deps` refuses a package or `subdir` that traverses or holds a symbolic link.

### 10.4 Constants

A module may bind fixed values at its top level:

```mo
max_attempts = 3
default_currency = "EUR"
```

A constant's type comes from its value, which must decide it; for anything
else, such as a list of anonymous functions, write a function with a
signature. Constants are computed once, before any other code of the program
runs, in the order of their dependencies. A constant depends on the constants
it uses, directly or through the functions it calls. So a constant may use one
written below it, or one in another module, but constants that depend on each
other in a cycle are an error. A constant that stops stops the program before
it starts. Module-level bindings are constants, not mutable state. An actor
declares its state separately (sections 11.5 and 11.7); handlers receive that state as
an argument and return any replacement state.

### 10.5 Always in scope

Always in scope: the built-in types of section 3, `Option` with `Some` and
`None`, `Result` with `Ok` and `Error`, `Ordering` with its cases, the
capability types, `FileError` with its cases, `SimulationError` with `ServiceDown` and `ToolFailed`,
`Entry` with `EntryKind` and its cases, `NetworkError`, and `SqliteError`. The cases of
`NetworkError` and `SqliteError` are not in scope by themselves: they are written
with `Network.` or `Sqlite.` in front, as in `Network.TimedOut` and
`Sqlite.OutsideFolder` (section 14). The functions of section 14 belong to their types' modules:
call them with a dot, as in `text.lines`, or through the module, as in
`Set.empty` and `Time.parse(text)`. So a local may be called `lines` or
`count` without clashing with them.

## 11. Capabilities and effects

### 11.1 What a function can touch

A function can affect or observe the world outside the program only through
capabilities it is handed as parameters. A capability's type names what it can
do: `Console` prints, `Files` reads and writes files, `Clock` tells the time.
So a function's parameter types are its complete list of effects, and a
function with no parameter that is or holds a capability only computes: given
the same arguments, it always gives the same result.

| Capability | Lets a program |
| --- | --- |
| `Args` | read its command-line arguments |
| `Env` | read environment variables |
| `Console` | print to standard output and standard error, and read standard input |
| `Files` | read and write files in one folder and the folders inside it |
| `ReadFiles` | only read them |
| `Clock` | read the current time and sleep |
| `Random` | draw random numbers |
| `Network` | open connections to other computers |
| `Connection` | send and receive bytes on one open connection |
| `Sqlite` | open and query SQLite databases in the program's folder |
| `Sqlite.Database` | run SQL statements and queries on one open database |
| `Command` | run confined external programs inside one folder (with `use Command`) |
| `SecureRandom` | draw cryptographically secure random bytes |
| `Files.File` | read, write, resize, sync and lock bytes at arbitrary offsets on one open file |
| `Processes` | spawn concurrent Mo processes, open mailboxes, and monitor, link or stop child processes |
| `Pid(T)` | send typed `T` messages to one mailbox |
| `Mailbox(T)` | receive typed `T` messages and exit or monitor signals from one mailbox |
| `MonitorRef` | identify one active process monitor |
| `ProcessId` | name one Mo process across monitoring, linking and stopping |

### 11.2 main

`main` lists the capabilities the program needs, in any order and at most one
of each type. The runtime hands over exactly those, so a program's whole
authority is on its first line. The `Files`, `ReadFiles`, `Sqlite` or `Command` it gets reach the
folder the program was started in. `main` can't list a `Connection`, a `Sqlite.Database`,
a `Files.File`, a `Command.Process`, a `Pid`, a `Mailbox`, a `MonitorRef` or a `ProcessId`: a program gets them only from a `Network`, a `Sqlite`, a `Files`, a `ReadFiles`, a `Command` or a `Processes`.

`main` returns nothing, and the program exits with status 0; or an `Int`, the
exit status, from 0 to 255; or `Result(Unit, E)` (exit 0 on `Ok(Unit)`) or
`Result(Int, E)` (validating and returning the `Int` exit status on `Ok(code)`),
where `Error(e)` prints `e`'s text form to standard error and exits with status 1.

```mo
## Prints the first line of each file named on the command line.
module Head

fn main(args: Args, console: Console, files: ReadFiles) : Result(Unit, FileError)
  for name in args.list
    text = try files.read_text(name)
    console.print(text.lines.first or "")
  end
  Ok(Unit)
end
```

### 11.3 Passing less

A capability can be narrowed before it is passed on. `files.within("reports")`
reaches only that folder, `files.read_only` returns a `ReadFiles`, which can
only read, `network.allow_hosts(["api.example.com:443"])` returns a
`Network` that opens connections only to the listed destinations, and
`command.within("work").allow_programs(["mo", "git"])` narrows a `Command` to
that folder and those program basenames, and `processes.max_children(n)` returns
`Result(Processes, Process.SpawnError)` with a capped child-process budget (section 14).
Calling `within` with a path that would leave the folder, such as `".."`, gives
a capability that reaches nothing (section 14). Pass each function the least it
needs:

<!-- mo-example: fragment -->
```mo
summary = try summarize(files.within("reports").read_only)
```

### 11.4 Rules

- Records may hold capabilities, so a function that needs several can take one
  record.
- Except at the spawn boundaries below, anonymous functions can't capture capabilities, or values holding them, when
  they can escape (bound to a name, stored, or returned); an inline lambda
  passed directly to a non-escaping function parameter borrows outer
  capabilities safely for the duration of that call. Otherwise pass capabilities
  as parameters.
- Only the runtime makes real capabilities. Tests, examples and promises use
  fakes (section 12.4).
- `MonitorRef` and `ProcessId` support `Equal` and `Hash`. Only `ProcessId`
  also supports `Text`. Other capabilities have no abilities.
- There are no log statements. To report something, print it or return it.

- A `Pid(T)` can be copied and sent. A `Mailbox(T)` belongs to its receiving
  process. At any depth, messages may contain only data, typed Pids, monitor
  references and process identifiers. Functions, actor handles and OS
  capabilities are excluded. Durable state excludes all capabilities.
- Workers passed to `Processes.spawn`, `Processes.spawn_linked` or their
  `Process` wrappers may capture message values, shareable capabilities,
  actor handles and closures whose captures obey the same rule. This applies
  through records and collections. A mailbox, file handle, connection,
  database handle, command process, random stream or test app cannot cross spawn.
- Mailboxes default to 256 entries and allow at most 4096. Handle the result of
  `pid.send(message)` (`Full`, `Dead` or `TooLarge` on failure). Supply a
  duration to `send_wait`, `receive`, `receive_signal` and `Process.ask`.
  Receive reports `Process.TimedOut` or `Process.Closed`. Ask uses
  `Process.AskTimedOut`. Constructor names remain unique within a module
  (section 4.2), including when imported under an alias.
- Use `processes.stop_process(id, timeout)` to request shutdown of a child owned by `processes`'s budget (`Process.NotOwner` otherwise). An absent
  process can yield `Process.NotAlive`. The keyword `stop` still reports a bug.
  Only spec code can construct `Processes.simulated(seed)`.

### 11.5 Actor handlers and persistence rules

A `durable actor Name ... end` declaration (section 11.7) can expose calls
through `api ... mcp "/mcp" ... end` (section 11.6). `mo run` of a durable-actor or
`api`-only entry module reports E1408; see sections 11.6 and 11.7.

An `actor` or `durable actor` block (section 11.7) names the private `state`
type and start value, local functions exposed under `calls`, zero or more `every`
timer handlers, and zero or more actor promises (section 12.2).

Clauses occur in this order: one `state`, one `calls` naming at least one
function, zero or more `every` clauses, then zero or more actor promises. Empty
actors and timer-only actors are refused (E0111). No function name may appear
twice anywhere in the block, including across calls and timers (E0099).

```mo
module Counter

durable actor Counter
  state Int = 0
  calls increment, snapshots
  every 1.minute tick
end

fn increment(state: Int, _now: Time, amount: Int) : (Int, Bool)
  (state + amount, true)
end

fn snapshots(state: Int, _now: Time) : List(Int)
  [state]
end

fn tick(state: Int, _now: Time) : Int
  state + 1
end
```

The start value has the declared state type. The runtime uses it only when
there is no saved state. Each callable is a function declared in this module
whose first two parameters are the state type and `Time`, the moment the call
arrived. The actor selects the local overload whose first parameter exactly
matches its state type, then requires that signature to contain no unresolved
generic parameters. Generic helpers can be called through concrete wrappers. An
actor block has no explicit generic-specialization syntax. The state, handler
inputs and handler results must contain neither capabilities nor function
values, including inside records, choices, tuples and collections.

Callable names cannot end in `?` (E0106). Arguments after State and Time, the
reply and any application error must have visible fields and cases, including
nested types (E0105). Imported wire types need their representation exposed with
`(..)`; types declared in this module are visible locally. Private actor state
need not be exposed. These wire checks run after the bare-state result check
E0101.

A callable updates stored state only when it returns `(State, Reply)` or
`Result((State, Reply), E)`. Returning exactly `State`, or `Result(State, E)`,
is an error (E0101). For a bare `State` result, the error offers two fixes: return
`(state, Unit)` to update state, or wrap the value in a record to return it as
read-only data. `Result(State, E)` receives no fixes. `mo fix` applies neither
alternative. The suggested adapters retain the callable's name and `##` comment,
rename the original function to a helper, and rebind the module's references to
that helper. A function on the module's `expose` line receives no fixes,
because a fix can't update callers in other modules. Nor does a function whose
name ends in `?`: it must return `Bool` (section 2.3), so neither adapter could
keep its name. Every other result shape is a read-only reply, including
`List(State)`, `Option(State)` and records containing state. Read-only calls
are neither logged nor saved. Logged and saved mean the actor's state and its
recovery log: a record of a failed call kept for diagnosis (section 13.4) is
neither, and keeping one never changes the state, the log or what recovery
restores.

Each `every` clause has a duration literal with a whole-number value of at
least 1, such as `1.minute` or `30.seconds`, and a local handler with exactly
the signature `(State, Time): State`. Simultaneous ticks follow the source
order of the `every` clauses. Unlike a call returning bare state, a timer
handler returns replacement state. Handlers remain ordinary functions that
examples, promises and tests can call directly.

Checking does not run an actor. This build checks, tests, formats and fixes
`actor` and `durable actor` modules, recording one descriptor in emitted
bytecode for each declared actor, while `mo run` of a `durable actor` or
`api`-only entry module reports E1408 (`mo run does not start durable actors; use mo serve`,
or `mo run does not start api servers; use mo serve`). Importing an actor module
does not start it.

`mo serve` (section 13.4) persists each `durable actor` in SQLite WAL/snapshots
(`<data>/service.sqlite` when one exists, or `<data>/actors/<Name>.sqlite` when
more than one exists) and exposes it publicly through `api` `mcp "/path"`
endpoints (MCP `"2025-06-18"`, section 11.6) or directly over `--admin-socket`
for operator views and `mo push` upgrades (MCP `"2025-11-25"`). On `--admin-socket`
and standalone durable-actor MCP, `structuredContent` is an object with `value`
on success or `error` on failure, one text-content block holds the compact JSON,
and runtime errors report an effect of `none`, `applied` or `unknown` on saved
state. An effect does not promise retry safety; an updating call whose response
is lost has an unknown effect from the client's perspective.

### 11.6 API servers

A module declares at most one HTTP and MCP server with `api ... end` (E0108). An
`api` block has at least one HTTP route (`get`, `post`, `put`, `patch` or
`delete`) or `mcp` endpoint, directly or inside `scope "/prefix" ... end` blocks
nested up to 8 levels deep, and optional `port` (`0` to `65535`, by default
`8000`, `1` to `64` `--workers`), `cors` (a nonempty single-line origin or
`"*"`), `sqlite name from "path"` (up to 16 relative paths inside `--data` with
no `..`), `actor name: ActorType` (up to 16 distinct actor types), `static
"/prefix" from "dir"` (up to 8 non-overlapping URL prefixes mapped to confined
relative folders inside `--data`, served before route dispatch on `GET` and
`HEAD` with MIME types, `ETag`/`If-None-Match` `304`, `X-Content-Type-Options:
nosniff` and `Cache-Control`), `auth Principal via handler` (where `Principal`
is a concrete `struct` or `enum` and `handler`, a local `fn` or imported
`Module.fn`, returns `Result(Principal, Error)`), `job "name" handler`, `job
"name" handler every Duration` or `job "name" handler every start` clauses (up to
16 distinct whitespace-free job names with positive integer `.second(s)`,
`.minute(s)`, `.hour(s)` or `.day(s)` intervals), `wrap handler` clauses (up to
16, counting those inside its `scope` blocks), and `status` clauses (E0108). A
`scope` block holds HTTP routes, `mcp` endpoints, `wrap` clauses and `scope`
blocks.

Each route names an HTTP method, a plain text path template (`""` inside a
`scope` or starting with `/`), and a non-generic, non-overloaded local `fn` or
imported `Module.fn`, with distinct `(method, shape)` pairs across the block
after concatenating enclosing `scope` prefixes and normalizing `:param` segments
(E0109). Route parameters bind by type and name in any order: `Principal`
(running `auth` before the handler and short-circuiting on `Error`),
`Option(Principal)` (running `auth` and passing `Some(m)` on `Ok(m)` or `None`
on `Error(_)`), `Api.Request`, `Sqlite.Database` (matching a `sqlite`
clause by parameter name, ignoring a leading `_`), an actor handle (matching an
`actor` clause by parameter name and type, ignoring a leading `_`), a capability (`Sqlite`,
`Network`, `Command`, `Clock`, `Random`, `SecureRandom`, `Files`, `ReadFiles`, `Env`, `Console` or `Processes`), a
`:param` scalar (`Int`, `Byte`, `BigInt`, `Decimal`, `Bool` or `Text`), an
`Option` scalar query parameter, a required scalar query parameter on `get` or
`delete`, or at most one `Json` request body parameter on `post`, `put` or
`patch` decoded strictly with `Json.from_json_strict` so invalid path segments,
missing or malformed query parameters, malformed JSON and unknown fields answer
status `422` without calling the handler (E0109). Each `job` handler is a
non-generic, non-overloaded local `fn` or imported `Module.fn` taking `payload:
Bytes`, `payload: Json`, or a concrete typed `payload: T` where `T` has `Json`
first, followed by any declared `Sqlite.Database`, `actor` or capability
parameters in any order, and returning `Unit` or `Result(Unit, E)` where `E` has
`Text` (E0108). `every start` and periodic jobs must accept `Bytes` or `Json`,
since they receive the encoded JSON value `null`. An unscheduled `job "name" handler` may also be triggered
asynchronously after a response commits via `res.with_job(name, payload)` or
`res.with_job_json(name, value)` (`Api.Effect.SpawnJob`, queued up to 256
pending spawns in `mo serve`). Committed 2xx and 3xx responses and successful
WebSocket upgrades can spawn jobs. Pending spawns are not durable; if the API
generation changes before a job starts, `mo serve` drops it and logs the reason.
Applications that need a durable queue can call `Arvo.Jobs.drain_once`
from their own worker or periodic job; `mo serve` does not drain it automatically.

A route returns `Api.Response`, `Unit` (status `204`), a `Json` value (status
`200`), or `Result` of one of those and either `Api.Response` or a concrete
error `enum` whose cases are visible and have `Json`. Every case of every error
`enum` returned by `auth` or any route is mapped once to a status code from
`100` to `599` with `status Case = code`, or `status Case(_) = code` when the
case carries fields, and a response encodes the error with `to_json` at that
status (E0110). Every `api` also serves OpenAPI 3.1.0 JSON at `GET
/openapi.json` (with route summaries from `##` comments, `bearerAuth` on
authenticated routes, parameter and body schemas from `Json.schema`, and mapped
error status codes), an interactive HTML page at `GET /docs`, `204` CORS
preflight on `OPTIONS` when `cors` is set, `405` when a path matches another
method, and `404` otherwise.

A job written `every start` runs each time the server starts and each time it
loads new code, before that code answers a request. The jobs run in the order
written, each with the payload `Json.Null`. If one returns `Error` or stops,
the jobs after it don't run: `mo serve` reports the job and its reason and exits
with status 1 without listening, and a server that is already running keeps the
code it has. The old code still answers requests while the new code compiles. Dispatch
pauses before the new code's start jobs run and resumes at activation or refusal. For an API with durable actors, checked startup (`--upgrade`
or `--adopt`) refuses `every start` jobs before activation; use a live push
instead. Because the job runs at every start, it leaves alone what an earlier
run already did (`CREATE TABLE IF NOT EXISTS`). `ApiTest.start` and
`ApiTest.send` run these jobs first, against the fakes the test passed. When one
fails there, every request answers status `500` with the text `job NAME failed
at start: REASON`. `ApiTest.run_job` runs only the job it names.

A `wrap handler` clause runs `handler` around every route of its `api` or
`scope` block and of the scopes inside it, wherever in the block the clause is
written. `handler` is a non-generic, non-overloaded local `fn` or imported
`Module.fn` that takes `req: Api.Request` first and `next: fn(Api.Request) :
Api.Response` second, then any declared `Sqlite.Database`, `actor` or capability
parameters in any order, and returns `Api.Response` (E0108). `next(req)` runs
what the handler wraps and returns its response: the wrappers inside this one,
then `auth`, the checks of the route's parameters and the route, so the response
may be a `401`, a `422` or a mapped error. A handler that never calls `next`
answers in the route's place. A route that takes `Api.Request` gets the request
that was passed to `next`; path parameters and a `Json` body parameter still
come from the request the server received. The wrappers of one block run in the
order written, the first outermost, and those of an enclosing block run outside
those of a scope. No wrapper runs for a static file, `/openapi.json`, `/docs`, a
CORS preflight, a `404` or a `405`.

A `get` route accepts a WebSocket by returning `Api.websocket(topics, to)` or `Api.websocket_with(topics, to, on_connect, on_close)` (or chaining `.with_ws_connect(path)` / `.with_ws_close(path)`). `mo serve` then completes the WebSocket handshake of RFC 6455 when the request asked for one and answers `426` when it did not; any other response of the handler, such as a `403`, is sent as it is. When `on_connect` is set, opening the socket dispatches a `POST` request to `on_connect` with the sanitized upgrade headers and an empty body (sending any non-empty response body back as a message, or closing with `1011` on status `>= 500`). Each text or binary message the client sends (including fragmented continuation frames) runs as a `POST` request to `to`, a path that may carry a query: the message is the body, the headers are those of the request that opened the socket without the upgrade headers and with `Content-Type: text/plain; charset=utf-8` for text frames or `Content-Type: application/octet-stream` for binary frames, and the wrappers, `auth` and parameter checks of that route apply. A non-empty response body goes back to that client as one WebSocket frame (`OP_BINARY` when `Content-Type` is `application/octet-stream` or the body is not valid UTF-8, and `OP_TEXT` otherwise). When `on_close` is set, closing the socket dispatches a `POST` request to `on_close` with `Content-Type: application/json` and body `{"code": <code>}`. The socket also receives the data of every event published to one of `topics` with `with_sse_publish`, one text message for each event, without the event's name. A message holds at most 65,536 bytes in either direction: `mo serve` closes the socket with code `1009` after a longer message, `1011` after a longer response, `1007` after invalid UTF-8 in a text message, `1003` after an unsupported opcode and `1002` after a frame that breaks the protocol. It sends a ping every 15 seconds and closes a socket that has sent nothing, not even the pong, for 45 seconds. A request for a WebSocket that carries an `Origin` header is answered `403` before a handler runs, unless that origin names the host in the request's `Host` header or is the origin the `cors` clause allows. `mo serve` isolates connection pools so up to 256 idle keep-alive connections, up to 256 server-sent event streams, and up to 256 WebSockets may be open independently (`503` when SSE or WebSocket capacity is full). A socket stays open across a reload and its next message runs the new code. In `mo test`, `ApiTest.send` returns the `101` response with its `WebSocketUpgrade` effect, and messages and hooks are tested as the `POST` requests they become.

An `mcp "/path" ... end` block inside `api` or `scope` serves MCP Streamable HTTP
(`"2025-06-18"`) on `POST` (requiring `Accept: application/json, text/event-stream`
and returning `Mcp-Session-Id` on `initialize`) and `DELETE` session termination.
Public `api` endpoints do not offer a GET notification stream (`405`). Standalone
durable actor and Unix admin MCP can stream tool changes. The public endpoint
matches its literal path, enforces a 10 MiB body limit (`413` above it), checks
`Host` against the listener and `--allow-host`, and accepts a browser `Origin`
only for that host or an explicitly configured origin. Enclosing `api`/`scope`
`wrap` middleware applies. Each entry has the form `[tool] ["wire_name"] target`: either
`ActorType.call_name`, which resolves the unique `actor` binding of `ActorType`
on the `api`, derives MCP `inputSchema`, `outputSchema`, and doc-comment
`description`, requires authentication if the API declares `auth`, and marks
`annotations.readOnlyHint = true` when the actor call
returns `Reply` or read-only `Result(Reply, E)` rather than `(State, Reply)` or
`Result((State, Reply), E)`; or a local `fn` or `Module.fn` handler accepting
typed JSON parameters plus any `api` dependency-injected parameters
(`Principal`, `Option(Principal)`, `Api.Request`, `actor` handles, `Sqlite.Database`,
capabilities) and returning `T` or `Result(T, E)` (E0109).

```mo
module Notes
use Api

struct Principal
  login: Text
end

enum NoteError
  Unauthorized
  NoteMissing(id: Int)
end

api
  port 8080
  cors "*"
  auth Principal via authenticate
  wrap no_store
  get "/notes/:id" read_note
  delete "/notes/:id" delete_note
  status Unauthorized = 401
  status NoteMissing(_) = 404
end

fn authenticate(req: Api.Request, env: Env) : Result(Principal, NoteError)
  return Error(Unauthorized) if req.bearer_token != Some(env.get("API_TOKEN") or "dev")
  Ok(Principal(login: "ada"))
end

fn no_store(req: Api.Request, next: fn(Api.Request) : Api.Response) : Api.Response
  next(req).with_header("Cache-Control", "no-store")
end

## Reads a note by id.
fn read_note(id: Int) : Result(Map(Text, Int), NoteError)
  return Error(NoteMissing(id: id)) if id <= 0
  Ok({"id": id})
end

## Deletes a note when authenticated.
fn delete_note(_user: Principal, id: Int) : Result(Unit, NoteError)
  return Error(NoteMissing(id: id)) if id <= 0
  Ok(Unit)
end

test "routes run in memory through ApiTest.send"
  env = Env.of({"API_TOKEN": "secret"})
  assert ApiTest.send(Notes, Api.get("/notes/7"), env).status == 200
  assert ApiTest.send(Notes, Api.delete("/notes/7"), env).status == 401
  assert ApiTest.send(Notes, Api.delete("/notes/7").with_bearer("secret"), env).status == 204
  assert ApiTest.send(Notes, Api.delete("/notes/7"), env).header("Cache-Control") == Some("no-store")
end
```

### 11.7 Actors

A module declares at most one in-process stateful actor capability with `actor Name ... end` or persistent `durable actor Name ... end` (E0111, E0099). Its clauses occur in order: `state Type = expr`, `calls fn1, fn2, ...` naming at least one local handler, zero or more `every Duration fn` timers, and zero or more `promise` or `promise on call` invariants (section 12.2); an `actor` has no `token` clause (E0111). `actor` and `Actor` are reserved, while `durable` and `calls` remain ordinary identifiers outside their clause positions.

`Name` is an opaque capability type (without abilities and never exposed with `(..)`): it can be listed once per actor type on `main` (section 11.2), bound with `actor name: Name` in an `api` block (section 11.6), passed as a function parameter, or started deterministically in tests with `Actor.start(Name)` or `Actor.start_at(Name, at)` and inspected with `Actor.state(handle)` (section 12.4). Actor state, call inputs and replies follow section 11.5's purity, visibility and update rules: a handler takes `(State, Time, ...)` and returns `Reply` (read-only), `(State, Reply)` (updating), or `Result((State, Reply), E)` (updating on `Ok`).

Calling `handle.call(args...)` (or `handle.call` with no extra arguments) sends a synchronous message into the actor's isolated heap and projects the state out, returning `Reply` or `Result(Reply, E)` and stopping the caller if the actor is stopped or the handler fails with a bug; `Actor.send(handle, Name.call, args...)` returns `Result(ProjectedReply, SimulationError)` instead. In `mo serve` and `mo run`, each non-durable `actor` runs in memory with serialized mailbox access, timers and supervisor restarts (5 failures in 60 seconds restart from its initial state, and 3 restarts in 10 minutes stop it); a `durable actor` started under `mo serve --data DIR` persists state transitions in SQLite WAL/snapshots (`<data>/service.sqlite` when one durable actor exists, or `<data>/actors/<Name>.sqlite` when more than one exists) across restarts and `mo push` reloads. `mo test` runs `Module.service.recovery` and `Module.service.promise.N` on every actor.

```mo
module RateLimit

actor RateLimiter
  state Map(Text, Int) = {}
  calls allow, hits
  every 1.minute clear

  promise on allow
    after.size >= before.size
  end
end

fn allow(state: Map(Text, Int), _now: Time, key: Text) : (Map(Text, Int), Bool)
  used = state.get(key) or 0
  if used >= 2: (state, false) else: (state.set(key, used + 1), true)
end

fn hits(state: Map(Text, Int), _now: Time, key: Text) : Int
  state.get(key) or 0
end

fn clear(_state: Map(Text, Int), _now: Time) : Map(Text, Int)
  {}
end

test "actor dot calls and fake clock"
  limiter = Actor.start(RateLimiter)
  assert limiter.allow("ada") and limiter.allow("ada")
  assert not limiter.allow("ada") and limiter.hits("ada") == 2
  Actor.advance(limiter, 1.minute)
  assert limiter.allow("ada")
end
```

## 12. Examples, promises and tests

A function's specification sits at the top of its body: its promises and
examples, then a blank line, then its code. Leaving out the blank line is not
an error; `mo format` writes it.

### 12.1 Examples

`examples` lists calls with their expected results. Each line is a `Bool`
expression, usually `call == expected`, and `mo test` checks every line:

```mo
fn initials(name: Text) : Text
  examples
    initials("Ada Lovelace") == "AL"
    initials("") == ""
  end

  firsts = name.words.filter_map(fn(word) word.chars.first end)
  Text.from_chars(firsts)
end
```

### 12.2 Promises

A `promise` states what must hold for every call. It has a body, an optional
label, and optional anchors:

- **an optional label**: a plain text literal after `promise` naming what is
  promised, when a short label helps;
- **a body**: one or more `Bool` lines over the parameters and `result`, the
  function's result, which must all be true;
- **optional anchors**: `allows` and `forbids` lines. Each gives every
  parameter and `result` a value, which the body must accept (`allows`) or
  reject (`forbids`).

```mo
fn ordered(a: Int, b: Int) : (Int, Int)
  promise
    result.0 <= result.1
    result == (a, b) or result == (b, a)
  end

  if a <= b: (a, b) else: (b, a)
end
```

When anchors are written, the compiler checks that the body accepts every
`allows` and rejects every `forbids`. `mo test` checks the body against the
function on many generated inputs, boundaries first, and fails any vacuous
condition: a condition that is always true, or an `a implies b` condition whose
left side `a` is never true across all `examples` and generated inputs. It
builds a type exposed without its insides only through a limited number of
calls to its module's exposed functions, other types from any values of their
fields, and capabilities as fakes. A value built that way can come with another
such value that the same call returned, so a `Lease` can arrive with the
`Queue` that issued it. A promise speaks about calls that return; a call that
stops on a generated input is reported as a bug, with the input. The boundaries
include each type's extremes, such as `Decimal`'s largest value and the last
instant of the year 9999, so a promise that passes holds for every call its
types allow. When an extreme stops a call, the report says so, as in "stops
with overflow when `amount` is `Decimal`'s largest value", and shows the two
fixes: return a failure for such inputs, or take a type whose module keeps its
values in range. Proofs come in a later version.

After a false promise, `mo test` tries smaller inputs, keeping only those that
still fail. For a hidden type, it shortens the recorded builder sequence and
simplifies the arguments to those calls; it never edits hidden fields. Values
used as same-call companions stay whole. Builder reduction and other input
shrinking share at most 200 additional subject calls and the original deadline;
the reported counterexample need not be the smallest possible one.

Recording is optional and bounded to 4096 builder recipes per generated tuple,
including recipes made during unsuccessful starts. Exhaustion does not change
which inputs can be generated or whether they pass. If that tuple fails with
incomplete recording, the report keeps the original failing input and adds
E1404 explaining that shrinking is limited.

For a generic function, `mo test` checks every concrete instantiation already
present in the program, including those supplied by anchors, examples and tests.
It keeps each complete list of type arguments as used; it does not combine
arguments from different uses or choose additional types. It generates and
shrinks values separately for each instance, and a failure names its concrete
types. This checks those instances, not every possible substitution for the
function's type parameters.

A promise about a whole actor is written in its `actor` or `durable actor`
block, after `calls` and any `every` timers. A step promise holds across every
step the actor takes: a call, a clock advance, or a crash and restart. Its
body reads `before`, `after` and `now`. A call promise, `promise on submit` (or
`promise "…" on submit`), holds after every call to that handler that replied,
and also reads the call's arguments by name and `reply`, what the caller
received. Any anchors give each of those names a value. `mo test` checks actor
promises on the recovery check's generated sequences (section 12.5) and reports
a failure as a short sequence that still fails.

```mo
module Counter

actor Counter
  state Int = 0
  calls add

  promise
    after >= before
  end

  promise on add
    after == before + amount.abs
  end
end

fn add(state: Int, _now: Time, amount: Int) : (Int, Unit)
  (state + amount.abs, Unit)
end
```

For a crash and restart, `before` is the state at the crash and `after` the
state once recovery and the restart's startup ticks have run. `reply` is `R` for
a call that returns `(State, R)` or a read-only `R`, and `Result(R, E)` for one
that returns `Result((State, R), E)`. A call parameter named `before`, `after`,
`now` or `reply`, an `on` that names none of the block's calls, or an actor
promise outside an `actor` block is E0107. An actor has at most 64 promises
(E1109).

There are no preconditions. What a caller must guarantee becomes a type, such
as a `Quantity` that its module never builds negative, or a failure, such as
`Error(InvalidAmount)`.

### 12.3 Tests

A `test` names a scenario in a sentence and checks it with `assert`. Tests
live in the same file as the code and see its private names. A name bound by
`assert ... is Pattern` stays in scope for the rest of its block:

<!-- mo-example: fragment -->
```mo
test "a quantity is read past spaces"
  assert parse_quantity(" 12 ") is Ok(n)
  assert n == 12
  assert parse_quantity("-1") == Error(Negative(value: -1))
end
```

### 12.4 Fakes

Tests, examples and promises make fake capabilities, which reach nothing
outside the program: `Console.fake()`, whose `printed` and `printed_errors` list
the lines written to standard output and standard error;
`Console.fake_input(lines)`, which also has those lines to read;
`Files.in_memory(files)`, from a map of paths to texts; `Clock.fixed(time)`;
`Random.seeded(n)`; `SecureRandom.seeded(n)`; `Args.of(list)`; `Env.of(map)`; `Network.fake(peers)`, from a
map of the requests it answers (section 14); `Sqlite.fake()` and
`Sqlite.in_memory()`, an in-memory SQLite capability (section 14);
`Command.fake(replies)`, from a map of encoded command exchanges (section 14);
`Processes.simulated(seed)`, a deterministic process scheduler (section 14);
`HttpServer.fake()`, a deterministic in-memory HTTP/SSE/WebSocket server capability with `open_fake` and `open_fake_ws` (section 14);
`Actor.start(ActorType)` and `Actor.start_at(ActorType, at)` for an actor handle
(with `Actor.send`, `Actor.state`, `Actor.advance`, `Actor.crash` and
`Actor.restart`); and `ApiTest.start(Module, ...)` (returning a reusable
`ApiTest.App` handle), `ApiTest.send(Module, request, ...)`,
`ApiTest.run_job(Module, name, payload, ...)` and `ApiTest.mcp_call(app, path,
tool, args, ...)` to dispatch an `Api.Request`, a background job or an MCP
`tools/call` request directly against `Module`'s `api` block in memory with
optional fake capabilities (synthesizing empty fakes for any capabilities
omitted). Fakes are made only there, never in a module's constants or its
functions. `printed` and `printed_errors` can be used only there too, where every
console is a fake, and using them anywhere else is an error.

`Actor.start(ActorType)` starts an actor at the default initial clock time with an
in-memory store and runs its startup ticks; `Actor.start_at(ActorType, at: Time)
: ActorType` sets the starting fake time (`E0098` outside tests, examples and
promises). `Actor.send(handle, ActorType.call, args...)` supplies state and the
current fake time, then returns `Result(R, SimulationError)` for the projected
reply `R` (`Reply` for `(State, Reply)` or read-only `Reply`, `Result(Reply, E)`
for `Result((State, Reply), E)`). `Actor.state(handle) : Result(State,
SimulationError)` reads the actor's current `State` without logging a write
(`E0098` outside tests, examples and promises). Only direct `ActorType.call`
selectors listed in `calls` are allowed. An application `Error(e)` is returned
as `Ok(Error(e))`; it does not count toward the failure limit. `ServiceDown`
means nothing was queued, and `ToolFailed` means a handler defect or work/memory
limit, with no update committed. A state-changing `Ok(r)` means committed.

Each `ToolFailed` counts toward the actor's failure limit: 5 within 60 seconds
of simulated time restart the actor from its last saved state, and 3 such
restarts within 10 minutes stop it, after which `Actor.send` and `Actor.state`
return `ServiceDown` (and dot calls `handle.call(...)` stop) until
`Actor.restart`. Dot calls invoke actor calls (`handle.call(...)`), while
`Actor.start`, `Actor.start_at`, `Actor.send`, `Actor.state`, `Actor.advance`,
`Actor.crash` and `Actor.restart` are called through `Actor`.

`Actor.advance(handle, by: Duration)`, `Actor.crash(handle)` and
`Actor.restart(handle)` return Unit. Advance visits each deadline in order,
supplies that deadline as `now`, and drains simultaneous timers in actor source
order. Zero does nothing. A crashed actor's clock advances without running
handlers. Before advancing a running actor, all due firings are counted
separately; more than 10,000 is a bug with no clock movement, execution or
commit. Negative advances and times beyond year 9999 are bugs. Each successful
operation returns with an empty mailbox. `send` is synchronous and cannot be
interrupted by `crash`.

Crash is idempotent. It discards live state, timers and supervisor history, but
retains the same open store and clock. Restart recovers through the real log
and snapshots, emits no replies for replay, and starts fresh supervision and
startup ticks. Restarting a running actor or selecting another actor's call is a
bug (or static `E0111`). Copies of an actor capability share its identity; its
last release closes the actor and its store. Helpers holding the handle may use
dot calls and `Actor.send`, `Actor.state`, `Actor.advance`, `Actor.crash` and
`Actor.restart`. Startup, timer, persistence and invalid-recovery failures stop
the test with a bug report, not a `SimulationError`. Arguments and replies are
copied into and out of the actor, limited to 128 levels of nesting, 1,048,576
values and 16 MiB encoded, including read-only and application Error replies;
read-only calls and `Actor.state` are not saved. A promise whose inputs include
an actor capability or `ApiTest.App` is E1400: `mo test` generates steps against
an actor only in its recovery check (section 12.5), which also checks the
promises written in its `actor` block (section 12.2).

A capability is a handle on something outside the program, and a fake is a
handle on something kept for the test. Every use of one fake sees the same
files and the same output: a file that `main` writes to a
`Files.in_memory(...)` fake can be read back, and a `Console.fake()` passed to
`main` shows afterwards what `main` printed.

<!-- mo-example: fragment -->
```mo
test "head prints the first line of each file"
  console = Console.fake()
  files = Files.in_memory({"a.txt": "one\ntwo\n"}).read_only
  assert main(Args.of(["a.txt"]), console, files) == Ok(Unit)
  assert console.printed == ["one"]
end
```

### 12.5 Recovery checks

`mo test` checks that every `actor` and `durable actor` in the program recovers
what it committed. Each actor gets one recovery check, named after its module,
as in `Counter.service.recovery`; its author writes nothing for it.

The check runs the actor on an in-memory store, as `Actor.start` does, through
generated sequences of steps. A step calls one of its handlers, advances the
clock, or crashes the actor and then restarts it. Call arguments are generated
from the handler's parameter types, as a promise's inputs are, and often reuse
values an earlier reply returned, keeping the values of one reply together, so a
sequence can acknowledge the job it leased. Every sequence ends with a crash
and a restart. Crashes fall between steps, never inside a commit.

After each restart, the recovered state must equal the state the actor held
just before the crash. Updating handlers commit each update before replying, so
that is the state an uninterrupted run reaches from the same committed updates
and timer firings. Equal means the same saved encoding, which is stricter than
`==`: a Map or Set keeps its order and a Float its bits. The state is compared
before the restart's startup ticks run; timers that fell due while the actor
was down are not run.

The check fails when a recovered state differs, or when recovery refuses the
store. Application errors, `ToolFailed`, failing timer handlers, `ServiceDown`
and the supervisor's restarts and stops are ordinary steps; after a stop, the
next step is a restart, compared against the state at the stop. When the start
value or an interval fails as the actor first opens, the check stops with that
failure.

The same sequences check the actor's promises (section 12.2): after each step
every step promise, and after each call that replied every promise on that
handler. Each is listed and selected as `Module.service.promise.N`, numbered in
source order, just before its actor's recovery check, and fails on its own. A
promise body runs under the same work limit as an actor call; one that runs past
it stops that promise.

Every check is listed and selected like any other (section 13.4). It runs its
whole plan: `--calls` sequences, 200 by default, each seeded from the actor's
module name and its number, so every run reports the same result. `--seconds`
does not apply. A sequence has at most 64 steps and 8 restarts.

A failing sequence is shrunk: steps are deleted, a crash always with its
restart, then arguments are simplified and advances shortened, within 200
additional sequence runs. A shorter sequence is kept only when it fails the
same check, and for a promise on the same line. The shrunk sequence runs once
more before it is reported, and fails the same way. The report numbers the
steps, a crash and its restart counting as two, and gives each tool call's
arguments as literal values and each step's outcome. A recovery failure shows
the state before the crash beside the state recovery produced; a promise
failure marks the step that broke it, shows the states before and after that
step, and points at the line that was false.

### 12.6 Mutants

`mo test FILE --mutants` also judges the checks themselves. A mutant is a copy
of the program with one small change to the code of one function, which `mo
test` makes on its own. Each change is of one of seven kinds, named in its
report:

- `boundary`: a comparison moved to its boundary, `<` and `<=` swapped, and `>`
  and `>=`;
- `negate`: a comparison negated, `==` and `!=` swapped, `<` made `>=`, `<=`
  made `>`, `>` made `<=`, and `>=` made `<`;
- `logic`: `and` and `or` swapped;
- `not`: a `not` removed;
- `arithmetic`: `+` and `-` swapped, and `*` and `/`;
- `bool`: a Bool literal flipped;
- `int`: an Int literal raised by one.

Each operator or literal in a function's code gives one mutant. Promises,
examples, tests, an actor block and code outside a function are never
changed. The functions changed are those of the file given and of the program
modules it imports; a library module's functions are changed only when `mo
test` is given that module. A mutant the checker refuses, such as `name or
"world"` made `name and "world"`, is dropped.

A mutant is killed when a check that passed on the program does not pass on
it: the check fails, stops with a bug, has an anchor fail, or takes more than
four times the steps it took on the program and more than 1,000,000. It is also
killed when the program no longer starts. Any check can kill a mutant: a
promise, an example, a test or a recovery check. A mutant runs only against the
checks that ran its function, cheapest first, and stops at the first that kills
it. A mutant that no check kills survives, and is an error, E1439, that names
the function, the line and the change; when no check runs that function at
all, the error says so.

Killing every mutant is a floor on how thoroughly a program's checks run its
code. It is not evidence that the checks catch the mistakes a person or agent
would make.

## 13. Running

### 13.1 Evaluation

Mo evaluates eagerly, left to right: a call's arguments, then the call; an
operator's left side, then its right. `and`, `or` and `implies` skip their right
side when the left decides the answer, and `x or default` on an `Option`
computes `default` only when `x` is `None`. `try` returns early, and `stop`
stops the program.

### 13.2 Bugs

A bug stops the program at once, with a report of what happened and where, and
exit status 70. These are bugs: overflow in `Int`, `Decimal` or `Duration`
arithmetic, or a time outside the years 1 to 9999; dividing by zero; reaching a `stop`;
using more stack, call depth or memory than section 13.4's limits allow, or
more memory than the machine has; calling a library function outside what it
accepts, such as `take(-1)` or `random.int(5, 5)`; two keys of a map literal
that turn out equal (section 3.8); an exit status outside 0 to 255; printing to
an output that is gone; having too many folders or too many connections open at
once; and a fake whose files make one path both a file and a folder (section 14). Bugs are never
caught.

### 13.3 Costs

Collection costs below count the nodes visited or copied. They exclude the cost of hashing or comparing a key.

| Operation | Cost |
| --- | --- |
| `get`, `size`, `first` and `last` on a list | `size` is constant. The others descend a 32-way tree. |
| `append` on a list, and assigning a `var`'s field | `append` visits a path in the list tree. Field assignment reuses an unshared record or copies the record's fields. |
| `get` on a map, and `has?` on a map or a set | Traverse a bitmap trie and look up the entry in the insertion-order tree. Keys with identical hashes share a bucket and are compared for equality. |
| `set` and `remove` on a map, and `add` and `remove` on a set | Visit the trie and the insertion-order tree. Removing entries can compact the insertion log. A numeric iteration cursor seeks in that tree to the next live entry. |
| `byte_count` | constant |
| `char_count`, `split`, `lines`, `contains?` | proportional to the text's length |
| `sort`, `sort_by` and `sort_by_desc` | n log n, and stable: equal keys keep their order |

A value is shared when two names, fields or collections hold it. Collection
updates reuse unshared nodes and copy shared nodes along the paths they change.
Other holders keep the old value.

### 13.4 The `mo` command

Each command is given the file of the program's main module; `mo check` and `mo
test` also accept a library module. `mo check [--emit=core|bytecode|symbols] FILE`
reports the program's errors or emits lowered Mo Core, disassembled bytecode, or
a compiler-exact symbol/call/test JSON index after those checks pass. With
`--emit=symbols --json`, success still writes one index object; a check failure
writes the usual diagnostic record stream. `--emit=symbols` cannot be combined
with `--upgrade-from`. `mo check --reuse [--json] FILE` reports the compiled
functions' parameter ownership, constructor allocations, and reuse instructions.
JSON reports include the instruction positions and their source byte spans when available.
Use `mo fix --dry-run` to inspect proposed fixes without changing a file. `--json`
writes the same diagnostics and edits as structured records.
Use `mo doc` with a library or topic name to look up its embedded signature
and reference prose. `--list` lists names and `--json` returns structured entries.
`mo run [--record PATH] [--root DIR] [--state-dir DIR] FILE [ARGS...]` runs a
`.mo` program or compiled `.bc` file with the arguments after the file's name.
`DIR` (default `.`) is the starting folder for `Files`, `ReadFiles`, `Command`
and `Sqlite`, unless `--state-dir` names another folder for `Sqlite`.
`mo run --sandbox [--root DIR] [--read-only] [--allow-hosts HOSTS]
[--timeout SECONDS] [--max-work N] [--json] FILE.mo [ARGS...]` runs source under
fail-closed capability and OS limits. It does not take `--record` or `--state-dir`.
`mo test [--sim [--sim-runs N] [--sim-duplicates] [--sim-crashes]] [--chaos [--chaos-runs N]] [--seed N] FILE` checks its examples,
promises and tests (`--sim` explores deterministic VOPR process schedules and fault shrinking across `N` seeds, `16` by default or `1` with `--seed`; `--chaos` injects host I/O faults). `mo test --record DIR FILE` writes a private `.motrace`
for each failing test and shrunk promise counterexample. `mo diff [OLD] NEW`
compares `NEW` against `OLD`, or against Git `HEAD` when `OLD` is omitted. It reports authority changes (capability
parameters and literal `within`, `read_only`, `allow_hosts`, `allow_programs` and `max_children` narrowings),
exposed signature, `api` route, `mcp` endpoint and `cors`, and actor call changes, state schema changes, and runs
`OLD`'s promises, actor promises and examples against `NEW`, exiting 1 when
authority expands or a contract fails or stops. `mo emit FILE -o OUT` checks the program as `mo check` does
and writes its bytecode to `OUT`; `-o` is required, and a library module has no
main to emit (E0079). `mo build [--root DIR] [--state-dir DIR] [--asset-dir DIR]
[--json] FILE -o OUT` packages a program's verified bytecode with the Mo VM in a
single executable for the host OS and architecture. The program needs a `main`.
The executable checks the bundled payload's SHA-256 before loading the bytecode.
The program takes the usual arguments. If given, the asset directory supplies the
embedded files seen by its `ReadFiles` capability. The root and state
directory options set the corresponding defaults for run time. `mo install FILE [--name NAME] [--bin-dir DIR] [--root DIR] [--state-dir DIR]` compiles a main program to verified bytecode and installs an executable launcher in `DIR` (`~/.local/bin` by default). `mo serve [FILE] --port N --data DIR [--actor NAME] [--bind HOST] [--workers N] [--watch] [--allow-host NAME] [--admin-socket PATH] [--ready-file PATH] [--upgrade [--migrate Module.fn] | --adopt]` runs a `durable actor` program, with or without an `api` block (sections 11.5, 11.6 and 11.7; omit `FILE` to restart recorded state; `--actor NAME` selects a durable actor store when more than one exists, storing one durable actor at `<data>/service.sqlite` and multiple at `<data>/actors/<Name>.sqlite`)
on 127.0.0.1, with its saved state in the folder `DIR`, which must exist;
`--allow-host` also accepts requests that give `NAME` as their host, as a proxy
in front of it does, and `mo serve FILE [--port N] [--bind HOST] [--workers N]
[--watch] [--data DIR] [--ready-file PATH] [--tls-cert FILE --tls-key FILE] [--inspector] [--record DIR]` runs an `api` server `FILE` declares (section 11.6)
over concurrent HTTP/1.1 keep-alive or native `rustls` TLS 1.2/1.3 HTTPS when `--tls-cert` and `--tls-key` are given (defaulting to `127.0.0.1`, `8` workers
from `1` to `64`, the `api` block's `port` or an ephemeral OS port when `--port 0` is given, and `.` for `--data`; `--ready-file PATH` atomically writes JSON with `url`, `port`, `pid`, `data_dir` and `started_at` once the listener is bound and ready; `--inspector` serves the local `/__mo` dashboard and refuses non-loopback `--bind` addresses and non-loopback `Host` headers; handshakes that exceed 10 seconds are closed, and isolated pools bound idle keep-alive connections, SSE streams, and WebSockets to 256 each), logging
sanitized request lines, pooling per-worker SQLite connections with automatic
rollback on defect, running declared `api` background jobs (periodic `every`
ticks, `every start` hooks, bounded `Effect.SpawnJob` spawns up to 256 queued jobs with up to 256 KiB per payload and 1 MiB per response), reloading changed `.mo` modules and
`mo.toml` path dependencies across a two-phase quiescent swap under `--watch`, and
isolating each request so a handler bug logs a failure and answers status `500`
without stopping the server. Public HTTP exposes the `api` block's routes,
static mounts and `mcp "/path"` endpoints. When
`--admin-socket PATH` is given, `mo serve` binds a mode-0600 Unix domain socket
at `PATH` exposing operator views (`/status`, `/actors`, `/traces`, `/reload`)
and `ProtocolServer` `/mcp` (`mo-*` views and `mo-upgrade-*` tools; use
`?actor=NAME` or `X-Mo-Actor: NAME` when multiple durable actors exist),
authenticated by OS filesystem permissions; `mo push FILE --admin-socket PATH`
pushes a typed live upgrade (with optional `--actor NAME`, `--base DIGEST` and `--migrate Module.fn`)
to a running durable actor.
`mo fetch --admin-socket PATH [--actor NAME] --export state|failure ID --out FILE`,
run on the same host, saves an export of the state or of one retained failure
over the admin socket to a new private file. `mo format` and `mo fix` rewrite the files they are given, and `mo format --stdin` formats standard input to standard output. `mo deps [--update]` fetches and locks git dependencies (including SemVer MVS `version` requirements and `subdir` monorepo subpackages) into `.mo/deps` and `mo.lock` (section 10.3), `mo mcp` runs the stdio MCP tool server for coding agents, and `mo lsp` runs the stdio Language Server Protocol server for editors.
`mo guide` needs no file. It prints a short guide for agents writing Mo,
matched to the installed version: how to work with the `mo` command, a small
complete program with its tests, and when a task is done. `mo guide operations`
prints the operational guide. `mo guide --reference` prints this reference.
`mo` exits with status 0 when everything passed, 1 when the program has errors
or an example, promise, test or recovery check fails, and 2 for a mistake in
the command itself. Once the program runs, `mo run` exits with the program's own status
(section 11.2), or 70 after a bug (section 13.2). `mo serve` exits with 0 after
SIGTERM or SIGINT, 1 when it cannot start the server or durable actor, 69 when repeated failures
stop a durable actor, 75 when another process holds saved state for longer than the
10 seconds it waits, and 70 when it dies any other way.

`mo test` runs every example, promise, test and recovery check unless it's told
which. Each has a full name: its function's name, or a test's module's, then
its kind and a number counted from 1 in source order, such as
`Wc.count.example.3` for the third example of `Wc.count`,
`Account.transfer.promise.1`, or `Wc.test.2` for the second test in `Wc`. A
recovery check's full name is its actor module's, then `service.recovery`,
and an actor promise's its actor module's, then `service.promise` and its
number (section 12.5). `--only NAME` runs the one with that full name, and can be given more
than once; `--in MODULE` runs one module's, still checking the whole program;
and `--list` prints the full names without running anything. `--strength DIR`
measures how many of the wrong versions in `DIR` the program's promises and
examples kill, and how many any of its checks kills; it takes no `--only`, `--in`, `--list` or `--calls`. `--jobs N` (`1` to `256`, by default the host's available cores; `--jobs 1` runs serially) parallelizes `--mutants` and `--strength` across worker threads while preserving deterministic output order. A selection that
matches nothing is a mistake in the command. `mo test --coverage
[--lcov PATH] [--json] FILE` reports executed lines, branch arms, and functions
with an executed promise in the user's modules. It uses the selected observations.
`--lcov` writes the line and branch results to PATH.

Each promise runs up to `--calls` generated inputs, 200 by default, and stops
after `--seconds`, 2 by default, passing on the inputs it reached; each actor
recovery check runs all of its `--calls` sequences (section 12.5). `mo test FILE
--mutants` runs every check with no time limit, then tries every mutant
(section 12.6) if all checks pass, and before the totals counts the mutants
tried, those killed by each kind of check and by the program no longer
starting, those that survived and those dropped. `--mutants` takes no `--only`,
`--in`, `--calls`, `--seconds`, `--max` limit, `--bundle` or `--strength`.
`--list` lists the selected checks without running anything, and with
`--mutants` also lists each mutant `--mutants` would try and how many mutants
each function has.

`mo run` and `mo test` limit what a program uses: `--max-stack` sets the bytes
of stack, by default 8 MiB; `--max-depth` the calls in progress at once, by
default 10,000; and `--max-heap` the bytes of memory, by default 1 GiB. Going
past one is a bug whose report names the limit (section 13.2). A call in tail
position takes its caller's place on the stack and doesn't count toward the
depth (section 5.3). A program can't set its own limits.

`mo history DIR [--actor NAME]` shows what a stopped durable actor's data folder holds, without
starting the server or running any of its code: the last snapshot of its
state and the sequence it was taken at, the messages logged after it by
sequence, handler, arrival time and argument sizes, and each retained failure
record with the build that recorded it (`--actor NAME` selects a store when `>1`
durable actors exist). It never waits for the folder and
refuses one a running server owns; `--recover` lets it first roll back a write
that a stopped server left unfinished. `mo replay FILE --failure ID (--data
DIR | --export ARTIFACT) [--actor NAME]` runs a retained failure's handler again on the state,
arrival time and arguments it recorded, and reports whether the same failure
was `reproduced`. `FILE` must be the unchanged program that recorded the
failure, and the `mo` that replays it the one that recorded it. `--fix
REVISED` then runs the handler of the same name in the program `REVISED` on
the same inputs, and its verdict is `verified` only when the original failure
reproduced and the revision succeeded. `mo replay FILE.motrace [--fix REVISED] [--to-test]`
replays a recorded main call, API request, or test failure offline or synthesizes a redacted
regression test. `mo rewind FILE.motrace [--step N] [--back N] [--watch-var VAR] [--inspect PATH] [--mcp]`
steps through a flight trace. Version 2 recordings made from Mo source include the loaded
workspace modules. Version 1 recordings use the source files at their recorded paths.
`mo rehearse --artifact ARTIFACT --old-bundle OLD --candidate CANDIDATE [--actor NAME]`
validates a candidate upgrade offline against an exported state artifact. `mo query FILE FUNCTION` runs a
function of the program over an exported or live state (`--export ARTIFACT` or
`--admin-socket PATH`, with `--actor NAME` when multiple durable actors exist) or over a retained failure's inputs (`--failure ID` with
`--data DIR`, `--export ARTIFACT` or `--admin-socket PATH`). The function takes
the state type of the selected durable actor in `FILE`, then for a failure `Time` and the handler's
arguments in order, and its parameters and result hold no capability or
function. A query takes `mo run`'s limits and `--max-work`, the instructions it
may run, by default 1,073,741,824. Each of these commands refuses an input it
cannot use before anything runs, naming what differs. They exit 0 when the
result they report holds, 1 when it does not or they refuse, and 2 for a mistake
in the command; `mo query` exits 70 when its function stops with a bug
(section 13.2).

`mo check --json`, `mo test --json`, `mo diff --json`, and `--json` on
`mo replay`, `mo query` and `mo history` write one JSON object per line to standard
output: first the format's version, then one for each error and for each
example, promise and test run or each outcome reported (including `mutant_killed`, `mutant_survived` and `mutant_summary` on `mo test --json --mutants`, and `strength_case` and `strength_summary` on `mo test --json --strength DIR`), and last the totals and
the exit status. Within a major version of the format, every field keeps its
name, type and meaning, and an error's code keeps its meaning; new fields and
new kinds of object may be added, so a reader skips what it doesn't know. A
message's wording may change. With `--json`, `mo run --sandbox`, `mo rewind`,
`mo push` and `mo rehearse` emit a single report or state object rather than
a version-and-totals stream.

## 14. The core library

Each function is listed under the type of its first parameter, written as it
is called with a dot: under **Text**, `split(separator: Text) : List(Text)` is
called as `text.split(",")`. A function written `Type.name(...)` is called
through the type's module. `pred` is a function returning a `Bool`. Calling a
function outside what it accepts, such as `take(-1)`, is a bug (section 13.2).
Every type with the `Text` ability also has `to_text : Text`, its text form,
and every type with `Order` has `compare(other: T) : Ordering` (section 9.2).

**Int**: `abs`, `min(b: Int)`, `max(b: Int)`, `pow(n: Int)` (`n` at least 0),
`floor_div(b: Int)`, `floor_mod(b: Int)`, and `wrapping_add`, `wrapping_sub`,
`wrapping_mul`, `saturating_add`, `saturating_sub` and `saturating_mul` (each
taking `b: Int`), all `: Int`. `checked_add`, `checked_sub` and `checked_mul`
`(b: Int) : Option(Int)`. `bit_and`, `bit_or` and `bit_xor` take `b: Int` and give the two's-complement bitwise result `: Int`; `bit_not : Int` complements every bit. `shl(n: Int)`, `shr(n: Int)` and `ushr(n: Int) : Int` shift left, arithmetic right and unsigned right; a count outside `0` to `63` is a bug. `to_decimal : Decimal`, `to_float : Float` (rounded
to the nearest float), `to_big : BigInt`, `to_byte : Option(Byte)`,
`to_char : Option(Char)`, `to_text : Text`. `seconds`, `milliseconds`,
`microseconds`, `minutes`, `hours` and `days : Duration`, also named `second`,
`millisecond`, `microsecond`, `minute`, `hour` and `day` respectively (3.9).

**[BigInt](../../lib/big-int.mo)**: the arithmetic operators, `abs`, `min(b: BigInt)`, `max(b: BigInt)`,
`pow(n: Int)`, `floor_div(b: BigInt)` and `floor_mod(b: BigInt)`, all
`: BigInt`; `to_int : Option(Int)`, `to_text : Text`, `BigInt.parse(text: Text) : Option(BigInt)`. **Byte**:
`to_int : Int`, `to_text : Text`.

**Decimal**: `abs`, `min(b: Decimal)`, `max(b: Decimal)`, `round(places: Int)`
(ties away from zero), `floor` and `ceil`, all `: Decimal`.
`to_int : Option(Int)` (`None` unless whole and in range), `to_float : Float`
(rounded to the nearest float), `to_fixed(places: Int) : Text` (rounded as
`round` does), `to_text : Text`. `places` is from 0 to 18.

**[Float](../../lib/float.mo)**: `Float.pi`, `Float.infinity`, `Float.nan : Float`, `Float.parse(text: Text) : Option(Float)`;
`abs`, `floor`, `ceil`, `round` (ties away from zero), `sqrt`,
`sin`, `cos`, `tan`, `asin`, `acos`, `exp`, `ln` and `log10`, all `: Float`;
`min(b: Float)`, `max(b: Float)` (IEEE 754 `-0.0 < +0.0` and NaN-propagating),
`atan2(x: Float)` and `pow(n: Float) : Float`; `nan?`, `infinite?` and `finite? : Bool`;
`to_int : Option(Int)` (`None` unless finite, whole, and strictly within signed 64-bit `Int`),
`to_decimal : Option(Decimal)`:
the number the float's text form writes, rounded to 18 places with ties to
even, so `0.1.to_decimal` is `Some(0.1)`, and `None` for not-a-number, the
infinities and anything beyond `Decimal`'s range; `to_text : Text`.

**[Text](../../lib/text.mo)**: `byte_count : Int`, `char_count : Int`, `empty? : Bool`,
`chars : List(Char)`, `bytes : Bytes`. `lines : List(Text)`: split where `\n`
or `\r\n` ends a line, without the line endings; `""` has none, a final line
break doesn't start another line, and a `\r` alone stays in its line.
`words : List(Text)`: split at ASCII white space, which alone gives none.
ASCII white space is space, tab, line feed, vertical tab, form feed and
carriage return. `split(separator: Text) : List(Text)`: the separator isn't
empty, and empty pieces are kept, so `"".split(",")` is `[""]`. `trim`,
`trim_start` and `trim_end : Text` (ASCII white space).
`starts_with?(prefix: Text)`, `ends_with?(suffix: Text)` and
`contains?(part: Text) : Bool`. `find(part: Text)` and `rfind(part: Text) : Option(Int)` give the first or last character index of `part`, or `None`; an empty `part` is found at `0` or `char_count`. `split_once(separator: Text)` and `rsplit_once(separator: Text) : Option((Text, Text))` split at the first or last nonempty separator, or give `None`; an empty separator is a bug. `slice(from: Int, to: Int) : Text` gives characters from `from` up to `to`, clamped to the end; negative positions are a bug. `drop_prefix(prefix: Text)` and
`drop_suffix(suffix: Text) : Option(Text)`: `None` when the text doesn't have
it. `replace(old: Text, new: Text)` (`old` isn't empty), `repeat(n: Int)` (`n`
is at least 0), `pad_left(width: Int)` and `pad_right(width: Int)`, all
`: Text`; padding adds spaces, counting characters, and leaves text that is
already as wide, or wider, unchanged, even for a width below 0.
`ascii_lowercase` and `ascii_uppercase : Text`. `to_int : Option(Int)`: an
optional `-` and ASCII digits, in the `Int` range, and nothing else.
`to_big : Option(BigInt)`: an optional `-` and ASCII digits of any size, and nothing else.
`to_decimal : Option(Decimal)`: an optional `-`, one or more ASCII digits, then
optionally `.` and 1 to 18 digits, in the `Decimal` range, and nothing else, so
`"1."` and `".5"` give `None`.
`to_float : Option(Float)`: an optional `-`, one or more ASCII digits,
optionally `.` and one or more digits, and optionally `e` or `E`, an optional
sign and one or more digits; or exactly `nan`, `inf` or `-inf`, the text forms
of section 9.2. It gives the nearest float, and `None` for anything else or for
a number too large to be a finite `Float`. `Text.from_chars(chars: List(Char)) : Text`.

**Char**: `code : Int`, `ascii_digit?`, `ascii_letter?` and
`ascii_white_space? : Bool`, `ascii_lowercase` and `ascii_uppercase : Char`,
`to_text : Text`.

**Bytes**: `size : Int`, `empty? : Bool`, `get(i: Int) : Option(Byte)`,
`decode_utf8 : Option(Text)`. `slice(from: Int, to: Int) : Bytes` gives the
bytes from position `from` up to, but not including, `to`, counted from 0. A
position past the end is the end, and `from` at or past `to` gives empty
`Bytes`; a negative position is a bug (13.2).
`Bytes.join(parts: List(Bytes)) : Bytes` gives all the parts, in order, as one
value. `to_hex : Text` encodes lowercase ASCII hex and
`Bytes.from_hex(text: Text) : Option(Bytes)` decodes ASCII hex (rejecting odd
lengths or non-hex characters). `to_base64url : Text` encodes unpadded URL-safe
Base64 (RFC 4648 section 5), and
`Bytes.from_base64url(text: Text) : Option(Bytes)` decodes it strictly
(rejecting invalid characters, length `1 mod 4`, `=` padding, and non-zero
trailing pad bits). `Bytes.empty : Bytes` is the zero-byte value.
`Bytes.zeroed(count: Int) : Bytes` returns `count` zero bytes; a negative count
or a count above 16 MiB is a bug (13.2).
`Bytes.from_list(bytes: List(Byte)) : Bytes` and `to_list : List(Byte)` convert
between `Bytes` and `List(Byte)`. `Bytes.from_u16_be(n: Int) : Bytes` encodes an
unsigned 16-bit big-endian integer (`0` to `65535`; outside that range is a
bug), `Bytes.from_u32_be(n: Int) : Bytes` encodes an unsigned 32-bit big-endian
integer (`0` to `4294967295`; outside that range is a bug), and
`Bytes.from_i64_be(n: Int) : Bytes` encodes a signed 64-bit big-endian
two's-complement integer. `push(byte: Byte) : Bytes` appends one byte, `concat(other: Bytes) : Bytes` joins two byte strings, and `find(needle: Bytes, from: Int) : Option(Int)` searches from byte index `from`; a negative `from` is a bug, empty `needle` is found at `from` within bounds, and a miss or start past the end gives `None`. The little-endian encoders and decoders `Bytes.from_u16_le`, `Bytes.from_u32_le`, `Bytes.from_i64_le`, `u16_le_at`, `u32_le_at` and `i64_le_at` follow their big-endian counterparts. `Bytes.from_f32_be`, `Bytes.from_f32_le`, `Bytes.from_f64_be` and `Bytes.from_f64_le(value: Float) : Bytes` encode IEEE 754 binary32 or binary64 in the named order, and `f32_be_at`, `f32_le_at`, `f64_be_at` and `f64_le_at(offset: Int) : Option(Float)` decode it. `u16_be_at(offset: Int) : Option(Int)`,
`u32_be_at(offset: Int) : Option(Int)` and
`i64_be_at(offset: Int) : Option(Int)` decode 2, 4 or 8 big-endian bytes
starting at `offset`, giving `None` when `offset < 0` or fewer than the needed
bytes remain. `compare_slice_at(offset: Int, len: Int, other: Bytes) : Option(Ordering)`
compares the `len` bytes starting at `offset` against `other` in unsigned byte
order without allocating a slice, giving `None` when `offset < 0`, `len < 0`,
or `offset + len` exceeds `size`.

**[BytesBuilder](../../lib/bytes-builder.mo)** is a small library module for appending byte, text, integer and floating-point encodings to a buffer, then `build`ing immutable `Bytes`; its append operations use `Bytes.push` and `Bytes.concat`. When the buffer is uniquely owned, appending a byte takes amortized constant time.

**[List](../../lib/list.mo)(T)**: `size : Int`, `empty? : Bool`. `get(i: Int)`, `first` and
`last : Option(T)`; `get` gives `None` for a position below 0 or past the end.
`append(x: T)`, `prepend(x: T)`, `concat(other: List(T))`, `reverse`,
`take(n: Int)` and `drop(n: Int)`, all `: List(T)`; `n` is at least 0, and
past the end they take or drop everything. `set(i: Int, x: T)` and
`remove_at(i: Int) : Option(List(T))`: `None` for a position that isn't there.
`map(f: fn(T) : U) : List(U)`, `filter(pred) : List(T)`,
`filter_map(f: fn(T) : Option(U)) : List(U)` (the values in the `Some`s),
`flat_map(f: fn(T) : List(U)) : List(U)`, `reduce(start: A, f: fn(A, T) : A) : A`
(from the left), `find(pred) : Option(T)`, `any?(pred)` and `all?(pred) : Bool`,
`count(pred) : Int`, `enumerate : List((Int, T))` (from 0),
`zip(other: List(U)) : List((T, U))` (as long as the shorter list).
`sort_by(key: fn(T) : K)` and `sort_by_desc(key: fn(T) : K) : List(T)` where
`K: Order`. `contains?(x: T) : Bool` where `T: Equal`. `sort : List(T)`, and
`min` and `max : Option(T)` (the first of equal elements), where `T: Order`.
`unique : List(T)`, `to_set : Set(T)` and
`group_by(key: fn(T) : K) : Map(K, List(T))` (keys in the order they first
appear), where `T` or `K` has `Hash`. `sum : T` where `T: Number` (`0` for an
empty list). On a `List(Text)`,
`join(separator: Text) : Text`; on a `List((K, V))`, `to_map : Map(K, V)`, in
which a key given more than once gets its last value and keeps its first
place, as with `set`.

**[Map](../../lib/map.mo)(K, V)**: `size : Int`, `empty? : Bool`, `get(key: K) : Option(V)`,
`has?(key: K) : Bool`, `set(key: K, value: V)`, `remove(key: K)` and
`update(key: K, default: V, f: fn(V) : V)`, all `: Map(K, V)`; `update` sets
the key to `f` of its value, or of `default` when it has none.
`take(key: K) : (Option(V), Map(K, V))` returns the removed value and the remaining map.
`keys : List(K)`, `values : List(V)` and `entries : List((K, V))`, in insertion
order.

**[Set](../../lib/set.mo)(T)**: `size : Int`, `empty? : Bool`, `has?(x: T) : Bool`; `add(x: T)`,
`remove(x: T)`, `union(other: Set(T))`, `intersection(other: Set(T))` and
`difference(other: Set(T))`, all `: Set(T)`; `to_list : List(T)`. `Set.empty`
is a constant: the empty set.

**Range**: `for` loops over it; `to_list : List(Int)`, `contains?(n: Int) : Bool`.

**[Option](../../lib/option.mo)(T)**: `x or default` (an operator) gives a `T`;
`or_fail(e: E) : Result(T, E)`; `map(f: fn(T) : U) : Option(U)`.

**[Result](../../lib/result.mo)(T, E)**: `map(f: fn(T) : U) : Result(U, E)`,
`map_error(f: fn(E) : F) : Result(T, F)`.

**[Time](../../lib/time.mo)**: `checked_add(d: Duration) : Option(Time)`, `to_text : Text`, and the
operators of section 3.9. `to_text` writes RFC 3339 in UTC, with `Z`, and a
fraction of a second only when there is one, as short as it can be:
`2026-10-12T02:15:00Z`, `2026-10-12T02:15:00.5Z`.
`Time.parse(text: Text) : Option(Time)` reads RFC 3339 text, such as
`2026-10-12T04:15:00.5+02:00`: `T` or `t` between the date and the time, at
most 6 digits of a fraction of a second, then `Z`, `z` or an offset, which it
converts to UTC. Anything else, including a 7th fraction digit or a leap
second (second 60), gives `None`. **Duration**: `in_milliseconds : Int` (rounded toward
zero), `in_seconds : Decimal` (exact), `to_text : Text`.

**Args**: `list : List(Text)`, the arguments after the program's name.
**Env**: `get(name: Text) : Option(Text)`.

**Console**: `print(text: Text)` and `error(text: Text)` write a line to
standard output or standard error; print other values with interpolation, as
in `console.print("#{count}")`. `read_line : Option(Text)` reads a line from
standard input, without its line ending, `\n` or `\r\n`, and gives `None` at
the input's end. Bytes that aren't valid UTF-8 become U+FFFD, the replacement
character, one for each maximal invalid subpart, as Unicode recommends: the start of a
valid sequence that ends too soon, or else a single byte. The
bytes `a`, FF, FE, `b` read as `a`, two U+FFFD, `b`. A fake also has `printed` and
`printed_errors : List(Text)`, with one entry for each line written. Using them
outside tests, examples and promises is an error (section 12.4).
`Console.fake() : Console`, `Console.fake_input(lines: List(Text)) : Console`.

**[Files](../../lib/files.mo)**: `read_text(path: Text) : Result(Text, FileError)`,
`read_bytes(path: Text) : Result(Bytes, FileError)`,
`write_text(path: Text, text: Text)` (replaces the whole file),
`write_bytes(path: Text, data: Bytes)` (replaces or creates the file with raw
bytes), `append_text(path: Text, text: Text)`, `remove(path: Text)`,
`rename(from: Text, to: Text)` (atomically renames one regular file to another
path inside the capability's folder, replacing any existing regular file at
`to`), `make_folder(folder: Text)`, each `: Result(Unit, FileError)`;
`open(path: Text) : Result(Files.File, FileError)` (opens an existing regular
file for random-access read/write without truncating, or creates it if missing);
`list(folder: Text) : Result(List(Text), FileError)`,
the names in the folder, sorted; `exists?(path: Text) : Bool`;
`within(folder: Text) : Files`; `read_only : ReadFiles`. Writing, renaming or
opening into a folder that doesn't exist gives `Error(NotFound(path: path))`;
`make_folder` makes the folder and any missing folders above it, and succeeds
if the folder already exists. `write_bytes`, `rename` and `open` refuse any
symbolic link (final or intermediate) with `Error(NotAllowed(path: path))` and
sync the parent folder on creation or rename.
**Files.File** is an open random-access binary file capability returned by
`Files.open` or `ReadFiles.open`, closed when dropped. Up to 64 files may be open at once; opening
another is a bug (13.2). `read_at(offset: Int, count: Int) : Result(Bytes, FileError)`
reads up to `count` bytes starting at `offset` (giving shorter or empty `Bytes`
at or past the end; a negative `offset`, negative `count`, or `count` above
16 MiB is a bug). `write_at(offset: Int, data: Bytes) : Result(Unit, FileError)`
writes all of `data` at `offset`, zero-extending if `offset` is past the current
end (a negative `offset` is a bug). `size : Result(Int, FileError)` gives the
current byte length. `truncate(size: Int) : Result(Unit, FileError)` shrinks or
zero-extends the file to `size` bytes (a negative `size` is a bug).
`sync : Result(Unit, FileError)` flushes the file's bytes to durable storage.
`lock_shared : Result(Unit, FileError)`, `lock_exclusive : Result(Unit, FileError)`
and `unlock : Result(Unit, FileError)` acquire and release advisory file locks bound
to the open handle (BSD `flock` on real files, released automatically when the handle
is dropped; in-memory fakes return `Error(Failed(path: path, reason: ...))` on
conflicting handles instead of deadlocking, and `unlock` succeeds on an unlocked
handle). On a read-only handle returned by `ReadFiles.open`, `write_at`, `truncate`,
`sync` and `lock_exclusive` return `Error(NotAllowed(path: path))` without touching
the file, while `read_at`, `size`, `lock_shared` and `unlock` work normally.
`entries(folder: Text) : Result(List(Entry), FileError)` gives the folder's
entries in `list`'s order, each an `Entry(name: Text, kind: EntryKind)` whose
kind is `File`, `Folder`, `Link` or `Other`; a link is reported, never
followed. `walk(folder: Text) : Result(List(Entry), FileError)` gives every
entry below the folder, each named by its path from the folder: a folder's
entries in `list`'s order, each folder followed by what's inside it. It doesn't
enter links, and stops at the first folder it can't read. A capability from
`within` or `read_only` holds its folder open while it's used, and having too
many open at once is a bug (13.2).
`Files.in_memory(files: Map(Text, Text)) : Files`. In such a fake, files are
stored as raw bytes (so `write_bytes`, `rename`, `open` and `Files.File`
operations behave identically to real files, while `read_text` gives
`Error(NotText(path: path))` on non-UTF-8 bytes), the folders are those its files are in, those `make_folder` made, and those whose
last file was removed, as on a disk, and `list` and `entries` give the names
directly inside a folder, each subfolder once. Files that make one path both a
file and a folder, as `{"a": "x", "a/b": "y"}` do, are a bug (13.2).
So are keys that aren't plain relative paths, such as `"/a"`, `"./a"`, `"a/"`, `"a//b"` or
paths containing NUL.
**[ReadFiles](../../lib/read-files.mo)** has `read_text`,
`read_bytes`, `open` (opening an existing confined regular file read-only as a `Files.File`, giving `Error(NotFound(path: path))` if missing), `list`, `entries`, `walk`, `exists?` and `within`. Paths are relative and use `/`; `"."` is the capability's own
folder, and no path can leave it. Given a path that contains NUL or would leave
the folder, such as `"../a.txt"`, reading, writing, removing and listing give
`Error(NotAllowed(path: path))`, and `exists?` gives `false`. Calling `within` with
such a path gives a capability that reaches nothing: every call on it that
returns a `Result` gives `Error(NotAllowed(path: path))`, and `exists?` on it gives
`false`. A path may pass through symbolic links that stay inside the folder,
and every operation follows them; a path through an absolute link, or one that
leads outside, is refused in the same way, and one through more than 40 links
gives `Error(Failed(path: path, reason: "too many links"))`. `remove` removes a
link itself, never what it points to. Listing a file, or making a folder where a file is,
gives `Error(Failed(path: path, reason: "not a folder"))`, and reading, writing,
appending to or removing a folder gives
`Error(Failed(path: path, reason: "is a folder"))`.

**[FileError](../../lib/file-error.mo)**: `NotFound(path: Text)`, `NotAllowed(path: Text)`,
`NotText(path: Text)`, when `read_text` finds a file that isn't valid UTF-8,
and `Failed(path: Text, reason: Text)`. Its text forms are
`PATH: no such file`, `PATH: not allowed`, `PATH: not text` and
`PATH: REASON`, as in `notes/a.md: no such file`.

**Clock**: `now : Time`, a bug if the system's clock is outside the years 1 to
9999; `sleep(duration: Duration)`, which waits on a real clock and advances a
fixed clock by `duration` (a bug if `duration` is negative or moves the time
outside the years 1 to 9999); `Clock.fixed(time: Time) : Clock`. **Random**:
`int(low: Int, high: Int) : Int`, from `low` up to, but not including, `high`,
which must be greater; `Random.seeded(seed: Int) : Random`. **SecureRandom**:
`bytes(count: Int) : Bytes` draws `count` cryptographically secure random bytes
(`0` to `65536`; outside that range is a bug, 13.2) from the operating system
CSPRNG, failing closed on error; `SecureRandom.seeded(seed: Int) : SecureRandom`
makes a deterministic fake in tests, examples and promises. **Args** and
**Env** fakes: `Args.of(list: List(Text))`, `Env.of(map: Map(Text, Text))`.

**[Network](../../lib/network.mo)**:
`connect(host: Text, port: Int, within: Duration) : Result(Connection, NetworkError)`
looks `host` up and opens an unencrypted TCP connection to `port`.
`connect_secure(host: Text, port: Int, within: Duration) : Result(Connection, NetworkError)`
opens a TCP connection to `port` and negotiates TLS 1.2 or newer, verifying the
peer's certificate chain against the system's root certificates and `host` (DNS
name or IP address). `within` is one deadline for the connection's whole life:
the lookup, the connect and handshake, and every `send` and `receive` after it.
Once it has passed, each of them gives `Error(Network.TimedOut)`.
`allow_hosts(hosts: List(Text)) : Network` returns a narrowed `Network` that
connects only to destinations matching `hosts`, where each entry is `"host"`
(any port, case-insensitive ASCII), `"host:port"`, `"[ipv6]"`, or `"[ipv6]:port"`
with `port` in `1..65535`; any other destination gets
`Error(Network.Refused(host: host, port: port))` without DNS lookup or socket
activity, a malformed entry is a bug (13.2), and chaining `allow_hosts`
intersects the allowed sets so authority never widens. **Connection**:
`send(bytes: Bytes) : Result(Unit, NetworkError)` sends all of `bytes`.
`receive(most: Int) : Result(Bytes, NetworkError)` waits for data and gives at
most `most` bytes of it, and empty `Bytes` when the other side has finished.
A connection has no `close`: it closes when the program no longer holds it. A
port outside 1 to 65,535, a `most` below 1 or above 1,048,576, and more than 64
connections open at once are bugs (13.2).

**NetworkError**: `UnknownHost(host: Text)`, for a name that doesn't exist, is
empty, is longer than 253 bytes or holds a NUL character; `Refused(host: Text, port: Int)`;
`TimedOut`; `Closed`, when the other side reset the connection, closed it
during a TLS handshake, or closed it before a `send` or TLS record finished;
`Broken(reason: Text)`, with the system's or TLS protocol's reason for anything
else; and `Certificate(reason: Text)`, when TLS certificate or host
verification fails. Its cases are written with `Network.` in front, in
expressions and in patterns, as in `Network.Refused(host: "example.org", port: 80)`,
so a program may give its own types cases with these names. Its text forms are
those of section 9.2, as in `Refused(host: "example.org", port: 80)`.

`Network.fake(peers: Map(Text, Map(Bytes, Bytes))) : Network` is a network that
answers from `peers`. A key of `peers` is a host and a port, as in
`"example.org:80"` or `"example.org:443"`, and its value maps the exact bytes a
connection sends to the bytes it then receives. `connect` or `connect_secure`
to a host and port that `peers` lacks gives
`Error(Network.UnknownHost(host: host))`. A connection collects what it is
sent, and its first `receive` looks up everything sent so far. With a reply,
`receive` hands it out, at most `most` bytes at a time, and then gives empty
`Bytes`. With none, every `receive` gives `Error(Network.Broken(reason: reason))`.
The reason quotes the first line sent, and, when `peers` holds a request that
starts with the same lines, the first line that differs. A `send` after the
first `receive` gives `Error(Network.Closed)`. A fake opens no connection, runs
no TLS and reads no clock: `within` is ignored, and a fake's connections don't
count toward the limit. The `Network` that `mo test` makes for a promise has no
peers. `Network.fake_scripted(scripts: List((Text, Text, List(Network.FakeReply)))) : Network` matches `Network.FakeReply` queues by
`(method, url_prefix)` when a connection sends a complete HTTP request: the
header terminator followed by any body declared by `Content-Length` or
`Transfer-Encoding: chunked`. It obeys `allow_hosts` narrowing and repeats the
final reply when its queue is exhausted. Each connection reads its own assigned
`Network.Respond(response: Http.Response)`, `Network.Fail(error: NetworkError)`,
or `Network.TruncateAfter(bytes: Int)` reply. Truncation closes the response
stream after `bytes` payload bytes; unmatched targets give
`Error(Network.Refused(host: host, port: port))` on receive. A scripted receive
before the request is complete gives `Error(Network.TimedOut)` without
consuming a reply.
`Network.recorded_calls(network: Network) : List(Network.RecordedCall)` returns
the `Network.RecordedCall(method: Text, url: Text, headers: List((Text, Text)), body: Bytes)`
entries for a fake network. Scripted entries are logged in request-completion
order, even when the connection never reads the reply.

<!-- mo-example: fragment -->
```mo
test "a fake network answers the request it holds"
  asked = "GET / HTTP/1.1\r\nHost: example.org\r\n\r\n".bytes
  network = Network.fake({"example.org:80": {asked: "HTTP/1.1 204 No Content\r\n\r\n".bytes}})
  assert network.connect("example.org", 80, 5.seconds) is Ok(connection)
  assert connection.send(asked) == Ok(Unit)
  assert connection.receive(8) == Ok("HTTP/1.1".bytes)
  assert network.connect("example.com", 80, 5.seconds) is Error(Network.UnknownHost(host: _))
end
```

**[Json](../../lib/json.mo)**, with `use Json`: `Json.parse(text: Text) : Result(Json, JsonError)`
reads JSON as RFC 8259 defines it, into this type:

<!-- mo-example: fragment -->
```mo
enum Json
  Null
  Boolean(Bool)
  Number(JsonNumber)
  String(Text)
  Array(List(Json))
  Object(Map(Text, Json))
end
```

An object keeps its keys in the document's order, and a key given twice is an
error. A `JsonNumber` keeps the number as it was written, and two are equal
when they're written the same: its `to_int : Option(Int)`,
`to_decimal : Option(Decimal)` and `to_float : Option(Float)` each give `None`
when the number doesn't fit, and `to_text : Text` gives it as written.
`to_decimal` never rounds: after the exponent and trailing zeros are applied,
a value that needs more than 18 decimal places gives `None`, so `1e-19` gives
`None` and `0.10` and `1.0e0` convert.
`Json.int(n: Int)` and `Json.decimal(d: Decimal)` make a number, and
`Json.float(f: Float) : Option(Json)` gives `None` for not-a-number and the
infinities, which JSON can't write. `json.to_text` writes compact JSON, and
`json.pretty` indents it by two spaces; both keep each object's order and each
number's text. A `JsonError(line: Int, column: Int, problem: JsonProblem)` says
where reading stopped, counting both from 1, and why: `UnexpectedEnd`,
`Unexpected(found: Char)`, `BadNumber`, `BadEscape` (including a lone surrogate
in a `\u` escape), `DuplicateKey(key: Text)`, or `TooDeep`, for arrays and
objects nested more than 128 deep.

`json.get(key: Text) : Option(Json)` gives a field of an object, and
`json.at(index: Int) : Option(Json)` an item of an array, counted from 0.
`json.path(steps: Text) : Option(Json)` follows steps separated by `.`, as in
`"items.0.user.login"`: a step is a key when the value is an object, and an
index written in ASCII digits when it is an array, so an object whose keys are
digits still works. The empty path is the value itself. A key that contains a
`.` can't be written in a path; `get` reaches it.
`text_at(steps: Text) : Option(Text)`, `int_at(steps: Text) : Option(Int)`,
`bool_at(steps: Text) : Option(Bool)` and
`list_at(steps: Text) : Option(List(Json))` give the string, the whole number,
the `Bool` or the array's items at a path. Every lookup gives `None` when the
path is absent or the value has another kind, and `int_at` also when the number
isn't a whole number that fits an `Int`. None of them stops the program.

**[Http](../../lib/http.mo)**, with `use Http`, is an HTTP/1.1 client over a `Network`. A program
builds a `Request` a step at a time and sends it, and gets a `Response`:

<!-- mo-example: fragment -->
```mo
struct Request
  method: Text
  url: Text
  headers: List((Text, Text))
  body: Bytes
  timeout: Duration
  body_limit: Int
end

struct Response
  status: Int
  headers: List((Text, Text))
  body: Bytes
end

enum HttpError
  BadUrl(url: Text)
  BadHeader(name: Text)
  Unreachable(NetworkError)
  BadResponse(reason: Text)
  NotJson(Json.JsonError)
  TooLarge(limit: Int)
end
```

`Http.get(url: Text)`, `Http.post(url: Text)`, `Http.put(url: Text)`,
`Http.patch(url: Text)`, and `Http.delete(url: Text)` give a `Request`.
`Http.request(method: Text, url: Text)` accepts any method. The request
starts with no headers, an empty body, a timeout of 30 seconds and a
`body_limit` of 16,777,216 bytes.
`request.add_header(name: Text, value: Text)` and its alias `request.header(name, value)`
append a header. `request.with_header(name, value)` replaces all headers of that name
ignoring ASCII case. `request.bearer(token)` replaces the authorization header with
`Bearer <token>`.
`request.query(name: Text, value: Text)` adds a query parameter to the URL, and
writes every byte of the name and the value as `%` and two hexadecimal digits
except ASCII letters, digits, `-`, `.`, `_` and `~`.
`request.form(pairs: List((Text, Text)))` sets the body to `pairs` written with
that same percent-encoding as `name=value` joined by `&`, with the content type
`application/x-www-form-urlencoded`;
`request.json[T](value: T)` uses the `Json` ability to write compact JSON with
`application/json`. `request.text(text: Text)` sets the UTF-8 body with
`text/plain; charset=utf-8`, and `request.bytes(content_type: Text, body: Bytes)`
sets a raw body. Each replaces the request's existing `Content-Type` headers. `request.within(timeout: Duration)` sets the timeout,
and `request.max_body(bytes: Int)` sets `body_limit`.
Each gives a new `Request`, and none of them fails: `send` reports a bad URL,
method or header.

`request.send(network: Network) : Result(Response, HttpError)` opens one
connection with the request's timeout as its `within`, writes the request,
reads the response to its end, and lets the connection close. A URL is
`http://` or `https://`, a host (including IPv4 and bracketed IPv6), then an
optional `:` and port from 1 to 65,535, an optional path and an optional query.
`Http` uses `Url.parse`, sends the bracketed IPv6 authority in the `Host` header,
and passes the bare IPv6 address to `Network`. Without a port it is 80 for `http://`
and 443 for `https://`, and without a path it is `/`. A URL of any other form,
or one with user information, a fragment, malformed percent escapes, a space, or a
control character, gives `Error(BadUrl(url))`. `send` opens its connection with `connect` for
`http://` and `connect_secure` for `https://`. A method that isn't ASCII letters gives `Error(BadHeader(name))` with
the method as the name. So does a header whose name is empty or holds a space,
a `:` or a control character, whose value holds a control character, or whose
name is `Host`, `Connection`, `Content-Length` or `Transfer-Encoding` in any
case, with the header's name. After any of these errors nothing was sent, so
nothing a program passes can add a line to a request. The client writes its own
headers first: `Host`, then `Connection: close` or `Connection: keep-alive` when enabled, then `Content-Length` when the
body isn't empty or the method is neither `GET` nor `HEAD`. The program's
headers follow, sorted by name without regard to case, and headers with the
same name keep the order they were added in.

A response's body ends where its chunks end when its `Transfer-Encoding` is
`chunked`, where its `Content-Length` says when there is no transfer encoding,
and otherwise where the server closes the connection. When used, the length
must be written in ASCII digits and all values must agree, whether on separate
header lines or in a comma-separated list. Empty list members are ignored, but
if length headers supply no length or give invalid or conflicting values, the
result is `Error(BadResponse(reason))`. The response to a `HEAD` request and one
with status 204 or 304 have an empty body. Any status is a response: 404 and 500 are not
errors, and a status from 100 to 199 is read like any other. Redirects
and connection pooling are opt-in. The client sends no automatic retries,
cookies, proxy requests, or compression negotiation. Headers longer than
65,536 bytes, a status line or
header line that is malformed, a line that doesn't end with a carriage return
and a line feed or that holds a control character other than a tab, another
transfer encoding or more than one, and a connection closed before the response
was whole each give `Error(BadResponse(reason))`. A body longer than the
request's `body_limit` (16,777,216 bytes unless `max_body` changed it) gives
`Error(TooLarge(limit: limit))`. A failure of the
network gives `Error(Unreachable(error))`, as in
`Unreachable(Network.TimedOut)`. An `HttpError`'s text forms are those of
section 9.2.

`response.ok? : Bool` is true for a status from 200 to 299.
`response.header(name: Text) : Option(Text)` gives the first header with that
name, without regard to case, and `response.headers_named(name: Text) : List(Text)`
gives every header value with that name in response order. `response.text : Option(Text)` gives the body
when it is UTF-8. `response.json : Result(Json, HttpError)` parses the body:
`Error(NotJson(error))` holds `Json.parse`'s error, and a body that isn't UTF-8
gives `Error(BadResponse(reason))`. `Http.decode_json[T](response) : Result(T, Json.JsonDecodeError)`
uses `Json.decode[T]` on the body. An open `Http.Stream` has `status`, `headers`,
and `header(name: Text)` accessors, also available as `stream_status`, `stream_headers`,
and `stream_header(name)`.

For a test, `Http.reply(status: Int, body: Text) : Response` gives a response
whose one header is its `Content-Length`, and
`Http.replies(exchanges: List((Request, Response))) : Map(Text, Map(Bytes, Bytes))`
gives what `Network.fake` takes: each request as `send` writes it, with its
response as a server would write it. The fake matches exactly, so a test's
request has the method, URL, headers and body of the request the program makes.
The order of `header` calls with different names doesn't matter. A request in
`exchanges` that `send` would refuse is a bug (13.2).

```mo
module Issues
use Http

fn title(network: Network, id: Int) : Result(Text, Http.HttpError)
  asked = Http.get("http://api.example.com/issues/#{id}").header("Accept", "application/json")
  response = try asked.send(network)
  return Error(Http.BadResponse(reason: "status #{response.status}")) if not response.ok?
  document = try response.json
  Ok(document.text_at("title") or "untitled")
end

test "a fake network answers an API call"
  asked = Http.get("http://api.example.com/issues/7").header("Accept", "application/json")
  network = Network.fake(Http.replies([(asked, Http.reply(200, "{\"title\": \"Crash\"}"))]))
  assert title(network, 7) == Ok("Crash")
  assert title(network, 8) is Error(Http.Unreachable(Network.Broken(reason: _)))
end
```

**[Unicode16](../../lib/unicode16.mo)**, following Unicode 16.0: `graphemes(text: Text) : List(Text)`,
`display_width(text: Text) : Int`, and `normalize_nfc`, `lowercase` and
`uppercase(text: Text) : Text`. `letter?(c: Char) : Bool` tests General_Category
L (`Lu`, `Ll`, `Lt`, `Lm`, `Lo`); `digit?(c: Char) : Bool` tests General_Category
`Nd` (decimal digits). Neither includes `Nl`, `No` or marks, and neither
normalizes or uses locale tailoring. These are code-point predicates, not
tests of the derived Alphabetic property or whole grapheme clusters.
`display_width` counts each user-perceived
character, as `graphemes` splits the text: 2 columns for an emoji (with its
selector, skin tone or joins), a flag, or one holding a wide or fullwidth
character; 0 for one made only of control characters, marks and invisible
characters; and 1 otherwise, ambiguous characters and a lone flag letter
included. A later runtime adds `Unicode17` beside it, so what a program computes
changes only when its `use` line does.

**[Sqlite](../../lib/sqlite.mo)**: `open(path: Text) : Result(Sqlite.Database, SqliteError)` opens or
creates a SQLite database at `path` inside the capability's folder (an existing
non-database file gives `Error(Sqlite.SqlFailed(message: ...))`, while an empty
file counts as a new database), checking paths by `Files`'s rules and checking
the database file and its `-journal`, `-wal` and `-shm` files for links so
anything leaving the folder gives `Error(Sqlite.OutsideFolder(path: path))`;
`open(":memory:")` opens a private ephemeral in-memory database without touching
any file; every connection runs with `PRAGMA foreign_keys = ON`.
**Sqlite.Database**: `run(statement: Text, values: List(Sqlite.Value)) : Result(Unit, SqliteError)`
executes one SQL statement with positional `?` parameters,
`execute(statement: Text, values: List(Sqlite.Value)) : Result(Sqlite.ExecResult, SqliteError)`
executes one statement and returns `Sqlite.ExecResult(changes: Int, last_insert_rowid: Int)`, and
`query(statement: Text, values: List(Sqlite.Value)) : Result(Sqlite.Rows, SqliteError)`
gives `Sqlite.Rows(columns: List(Text), rows: List(List(Sqlite.Value)))`, and
`exec_batch(statement: Text) : Result(Unit, SqliteError)` executes a semicolon-separated batch without parameters or result rows. More
than 16 databases open at once is a bug (13.2); a statement longer than
1,048,576 bytes, more than 32,766 parameters, a parameter count mismatch,
multiple statements, embedded NUL, invalid UTF-8 result text or invalid SQL
gives `Error(Sqlite.SqlFailed(message: ...))`; and `ATTACH`, `DETACH`,
`VACUUM INTO`, extension loading and disk temporary storage give
`Error(Sqlite.NotPermitted(reason: ...))`.

**Sqlite.Value**: `Null`, `Integer(Int)`, `Real(Float)`, `String(Text)`, and
`Blob(Bytes)`. **SqliteError**: `OutsideFolder(path: Text)`,
`NotPermitted(reason: Text)`, and `SqlFailed(message: Text)`. The cases of both
types are written with `Sqlite.` in front, in expressions and in patterns, as in
`Sqlite.Integer(7)` and `Sqlite.NotPermitted(reason: _)`. Both have text forms
and comparisons. `Sqlite.transaction(db: Sqlite.Database, work: fn(Sqlite.Database) :
Result(T, E), on_sql: fn(SqliteError) : E) : Result(T, E)` and
`Sqlite.transaction_with(db: Sqlite.Database, ctx: C, work: fn(Sqlite.Database, C) :
Result(T, E), on_sql: fn(SqliteError) : E) : Result(T, E)` run `work` inside
`BEGIN IMMEDIATE`, committing on `Ok` and
rolling back on `Error` while preserving `work`'s error value, and
`Sqlite.decode[T](rows: Sqlite.Rows) : Result(List(T), SqliteDecodeError)`,
`Sqlite.decode_one[T](rows: Sqlite.Rows) : Result(T, SqliteDecodeError)` and
`Sqlite.decode_optional[T](rows: Sqlite.Rows) : Result(Option(T),
SqliteDecodeError)` decode SQL columns by each field's `as "wire_name"` (or field name) into a struct `T` whose
fields are `Int`, `Bool` (`0` or `1`), `Float` (`Real` or `Integer`), `Text`,
`Bytes`, `Decimal`, `Time`, `Date.Date`, `Option(U)` (`Null` gives `None`) or
any `Json` type decoded from JSON text, reporting `MissingColumn(name: Text)`,
`TypeMismatch(column: Text, expected: Text, got: Text)`, `InvalidValue(column:
Text, reason: Text)` or `ExpectedOneRow(got: Int)`.

`Sqlite.fake() : Sqlite` and `Sqlite.in_memory() : Sqlite` make an empty
in-memory SQLite capability that touches
no file. Opening the same path twice on one fake shares the same database, while
distinct fakes share nothing, and escaping paths give
`Error(Sqlite.OutsideFolder(path: path))` as on a real `Sqlite`. The `Sqlite`
that `mo test` makes for a promise starts empty. In tests, examples and promises, `db.stats() : Sqlite.QueryStats` returns `Sqlite.QueryStats(query_count: Int, exec_count: Int, statements: List(Text))` counting `query` and `run`/`execute` calls on a fake `Sqlite.Database` that reach execution. It retains the first 4,096 parameterized SQL statement templates without bound parameter values. `db.reset_stats() : Unit` clears the counters and history.

<!-- mo-example: fragment -->
```mo
test "a fake sqlite database shares state across opens"
  sqlite = Sqlite.fake()
  assert sqlite.open("app.db") is Ok(db)
  assert db.run("CREATE TABLE t(n INT)", []) == Ok(Unit)
  assert db.run("INSERT INTO t VALUES (?)", [Sqlite.Integer(7)]) == Ok(Unit)
  assert sqlite.open("./app.db") is Ok(same)
  assert same.query("SELECT n FROM t", []) ==
    Ok(Sqlite.Rows(columns: ["n"], rows: [[Sqlite.Integer(7)]]))
end
```

**[Api](../../lib/api.mo)**, with `use Api` (loaded automatically for modules declaring `api`), defines `Request(method: Text, path: Text, query: List((Text, Text)), headers: List((Text, Text)), body: Bytes)`, `Effect` (`SseSubscribe(topics: List(Text), last_event_id: Option(Text))`, `SsePublishEffect(topic: Text, event: Option(Text), data: Text)`, `SseRelayEffect(spec: SseRelay)`, `WebSocketUpgrade(topics: List(Text), to: Text, on_connect: Option(Text), on_close: Option(Text))`, and `SpawnJob(name: Text, payload: Bytes)`), and `Response(status: Int, headers: List((Text, Text)), body: Bytes, effects: List(Effect))` for section 11.6's HTTP servers and `ApiTest.send`. `Api.request(method: Text, target: Text)` and `Api.get`, `Api.post`, `Api.put`, `Api.patch` and `Api.delete(target: Text)` split `target` at `?` into a normalized path and percent-decoded query list; `with_header(name: Text, value: Text)`, `add_header(name: Text, value: Text)`, `with_bearer(token: Text)`, `with_query(name: Text, value: Text)`, `with_json(value: T)` (where `T: Json`), `with_text(body: Text)` and `with_bytes(body: Bytes, content_type: Text)` build requests; and `header(name: Text) : Option(Text)`, `headers_named(name: Text) : List(Text)`, `bearer_token : Option(Text)`, `query_param(name: Text) : Option(Text)` and `text : Option(Text)` inspect them. `Api.response(status: Int, headers: List((Text, Text)), body: Bytes)`, `Api.json_response(status: Int, value: T)` (where `T: Json`), `Api.text_response(status: Int, body: Text)`, `Api.html_response(status: Int, html: Text)`, `Api.no_content()`, `Api.redirect(location: Text)` (`302`), `Api.redirect_see_other(location: Text)` (`303`), `Api.redirect_with(status: Int, location: Text)` (`301`, `302`, `303`, `307` or `308`), `Api.sse_response(events: List((Option(Text), Text)))`, `Api.sse_stream(topics: List(Text), initial: List((Option(Text), Text)))`, `Api.sse_stream_with(topics: List(Text), last_event_id: Option(Text), retry_ms: Option(Int), initial: List((Option(Text), Text)))`, `Api.with_sse_relay(res: Api.Response, net: Network, relay: Api.SseRelay) : Api.Response`, `Api.sse_relay_stream(net: Network, initial_events: List((Option(Text), Text)), relay: Api.SseRelay) : Api.Response` (the relay helpers require a `Network` capability and enforce its `allow_hosts` allowlist before attaching `SseRelayEffect`), `Api.websocket(topics: List(Text), to: Text)` and `Api.websocket_with(topics: List(Text), to: Text, on_connect: Option(Text), on_close: Option(Text))` build responses, and a response has `with_header(name: Text, value: Text)`, `add_header(name: Text, value: Text)`, `with_ws_connect(path: Text)`, `with_ws_close(path: Text)`, `with_job(name: Text, payload: Bytes)`, `with_job_json(name: Text, payload: T)` (where `T: Json`), `ok? : Bool`, `header(name: Text) : Option(Text)`, `headers_named(name: Text) : List(Text)`, `sse_subscribe_topics : List(Text)`, `sse_published_events : List(SsePublish)`, `sse_relay_spec : Option(SseRelay)`, `spawned_jobs : List((Text, Bytes))`, `text : Text` and `json : Result(Json, Json.JsonError)`. In tests, examples and promises, `ApiTest.start(Module, ...caps) : ApiTest.App` starts an opaque test capability handle for `Module`'s `api` block (synthesizing empty fakes for omitted capabilities and sharing those fake capabilities across copies and helpers), with `app.send(req: Api.Request) : Api.Response`, `app.run_job(name: Text, payload: Json) : Result(Unit, Text)`, `app.mcp_call(path: Text, tool: Text, args: Json) : Api.Response` (`ApiTest.mcp_call(app, path, tool, args)`), `app.routes() : List(ApiTest.RouteSpec)` (`RouteSpec(method: Text, path_template: Text, auth_mode: Text, has_json_body?: Bool, job_names: List(Text))`) and `app.openapi_json() : Text`.

**[Command](../../lib/command.mo)**, with `use Command`, runs confined external programs without a
shell: `command.run(program: Text, args: List(Text), within: Duration) : Result(Command.Output, Command.CommandError)`
resolves `program` (a plain basename with no `/`, `\`, `.` or `..`) and runs it
directly with `args` inside `command`'s working folder, closing extra file
descriptors, enforcing `within` (`1.millisecond` to `1.hour`, up to 64
arguments and 4 MiB per output stream; outside those bounds `within` and
argument count are bugs, 13.2), and on Linux confining filesystem writes to the
working folder and a fresh temporary folder while blocking network sockets via
Landlock and seccomp. `Output(status: Int, stdout: Text, stderr: Text)` has
`ok? : Bool` (`status == 0`), `Command.output(status, stdout, stderr)` and
`Command.ok_output(stdout)`; `CommandError` has `OutsideFolder(path: Text)`,
`NotPermitted(program: Text)`, `TimedOut`, `OutputTooLarge` and
`SpawnFailed(reason: Text)`. `command.within(folder: Text) : Command` narrows
the working folder by `Files`'s containment rules, and
`command.allow_programs(programs: List(Text)) : Command` monotonically
intersects allowed program basenames so disallowed or path-bearing names fail
with `Error(Command.NotPermitted(program: program))`,
`command.allow_loopback(net: Network) : Command` requires a `Network` capability whose allowlist permits loopback (`127.0.0.1`, `localhost`, or `::1`), permits TCP connections inside Linux Landlock and seccomp confinement to ports listening on loopback at child start while blocking `socket(AF_UNIX, ...)` filesystem Unix sockets, UDP/raw sockets, and unlisted destination ports (note: Linux Landlock `NetPort` rules filter by TCP port number rather than IP address), and `command.spawn(program: Text, args: List(Text)) : Result(Command.Process, Command.CommandError)` starts a supervised child process capability (up to 32 open at once) supporting `proc.pid : Int`, `proc.alive? : Bool`, `proc.kill() : Result(Unit, Command.CommandError)` and `proc.wait(within: Duration) : Result(Command.Output, Command.CommandError)`, automatically killing and reaping any still-running child process tree when the last copy of `proc` is dropped. In tests, examples and
promises, `Command.fake(Command.replies(exchanges)) : Command` answers `(Spec, Output)`
pairs built with `Command.spec(program: Text, args: List(Text)) : Spec` and
`spec.in_folder(folder: Text) : Spec` without spawning a process (for both `run` and `spawn`); the `Command`
that `mo test` makes for a promise starts with no replies. Real `spawn` and commands with enabled loopback access require Linux confinement and return
`Command.SpawnFailed` when it is unavailable.

<!-- mo-example: fragment -->
```mo
test "a fake command capability enforces folder and program narrowing"
  replies = Command.replies([
    (Command.spec("mo", ["test", "app.mo"]).in_folder("work"), Command.ok_output("1 passed\n"))
  ])
  cmd = Command.fake(replies).within("work").allow_programs(["mo"])
  assert cmd.run("mo", ["test", "app.mo"], 5.seconds) is Ok(out) and out.ok?
  assert cmd.run("curl", ["http://x"], 5.seconds) == Error(Command.NotPermitted(program: "curl"))
end
```

**[Crypto](../../lib/crypto.mo)**, with `use Crypto`, provides pure-Rust cryptographic primitives:
`Crypto.sha256(data: Bytes) : Bytes`, `Crypto.hmac_sha256(key: Bytes, data: Bytes) : Bytes`,
`Crypto.constant_time_eq?(a: Bytes, b: Bytes) : Bool`,
`Crypto.seal(key: Bytes, nonce: Bytes, plaintext: Bytes, aad: Bytes) : Result(Bytes, Crypto.CryptoError)`
(AES-256-GCM with a 32-byte key and 12-byte nonce, returning ciphertext plus its
16-byte authentication tag),
`Crypto.open(key: Bytes, nonce: Bytes, ciphertext: Bytes, aad: Bytes) : Result(Bytes, Crypto.CryptoError)`
(verifying the 16-byte tag before releasing plaintext, returning
`Error(Crypto.DecryptionFailed)` on any mismatch or truncation),
`Crypto.hash_password(password: Text, salt: Bytes) : Result(Text, Crypto.CryptoError)`
(scrypt `ln=15,r=8,p=1` in self-describing PHC format with an explicit 16-to-128-byte
salt), and `Crypto.verify_password(password: Text, encoded: Text) : Bool`.
`CryptoError` has `InvalidKeyLength(expected: Int, got: Int)`,
`InvalidNonceLength(expected: Int, got: Int)`, `InvalidSaltLength(got: Int)`,
`DecryptionFailed` and `EncodingFailed(reason: Text)`.

**[Date](../../lib/date.mo)**, with `use Date`, provides an opaque validated Gregorian calendar `Date`
in years 1 to 9999 with `Equal`, `Hash`, `Order`, `Text` (`"YYYY-MM-DD"`) and
`Json` (`"YYYY-MM-DD"`), plus `Weekday` (`Monday` through `Sunday`),
`Date.from_ymd(year: Int, month: Int, day: Int) : Option(Date)`,
`Date.parse_iso(text: Text) : Option(Date)`, `Date.from_time_utc(t: Time) : Date`,
`to_iso : Text`, `year`, `month`, `day : Int`, `year_month : Text`,
`weekday : Weekday`, `Date.days_in_month(year: Int, month: Int) : Int`,
`add_days(days: Int) : Option(Date)`,
`add_months(months: Int) : Option(Date)` (clamping month-end days safely, e.g.
`2026-01-31` plus 1 month is `2026-02-28`), `days_between(a: Date, b: Date) : Int`,
`first_of_month : Date`, `end_of_month : Date` and `short_label : Text`.

**[Inspect](../../lib/inspect.mo)**, with `use Inspect`, builds structured inspector projections rendered
by `--admin-socket`, `/__mo` and `mo rewind`: `InspectView` (`Summary(text: Text)`,
`Table(title: Text, columns: List(Text), rows: List(List(Text)))`,
`Tree(label: Text, children: List(InspectView))`,
`KeyValues(title: Text, entries: List((Text, Text)))` and
`Diff(before: Text, after: Text)`), constructed with `Inspect.summary`,
`Inspect.table`, `Inspect.tree`, `Inspect.key_values` and `Inspect.diff`, and
encoded via `Inspect.to_json(view: InspectView) : Json` and
`Inspect.render_json(view: InspectView) : Text`.

**Option and Result** add lazy callbacks. `Option.and_then` runs on `Some` and
`or_else` supplies a fallback for `None`. `filter` drops a value when the predicate
is false. `some?` and `none?` test the case, `flatten` joins nested options, and
`zip` pairs two present values. `to_result(error)` is equivalent to `or_fail(error)`.
`Result.and_then` runs on `Ok` and `or_else` can recover from `Error`.
`unwrap_or` returns its fallback for an error. `ok?` and `error?` test the case,
and `ok` and `error` return the corresponding payload as an option.

**List** provides `try_map`, which stops on the first `Error`, and `partition`,
which returns the matching and remaining items in order. `find_index` returns the
first matching index and `find_map` the first `Some`. `take_while` and `drop_while`
work on the leading run of matching items. `slice(from, to)` uses zero-based,
half-open indices clamped to the list. `chunks(width)` includes a short final
chunk and `windows(width)` returns overlapping full windows. Both return an empty
list for nonpositive widths. `pop_first` and `pop_last` return the removed item
as an option and the remaining list.

**Map and Set** offer `contains?` as an alias of `has?`. `Map.merge` uses the
right-hand value for shared keys and `merge_with` calls a resolver with the
left value followed by the right value. Both retain left-hand key positions
and append new keys in right-hand order. `map_values` acts on values, and
`filter`, `filter_map`, `any?`, and `all?` pass the key and value separately.
`Set.subset?` and `disjoint?` test membership relationships.
`symmetric_difference` keeps elements in only one input, in left-then-right order.
`filter`, `map`, `any?`, and `all?` visit elements in insertion order.

**Text and [Bytes](../../lib/bytes.mo)** support custom padding and byte searches. `Text.pad_left_with(width, fill)`
and `pad_right_with(width, fill)` use one `Char` per added position and count
Unicode scalar values. `Bytes.contains?`, `starts_with?`, and `ends_with?`
match raw bytes, including an empty match at either end.

**[BTreeMap](../../lib/b-tree-map.mo)**, after `use BTreeMap`, is an ordered map with `new()`, `empty?`,
`get`, `set`, `remove`, and `contains?`. Keys use `Order`. `first` and `last`
return optional pairs. `pop_first` and `pop_last` also return the updated map.
`range(from, to)` selects keys in the half-open range. `keys`, `values`, and
`entries` traverse in key order. `equals?` compares entries, `to_text` displays
them, and `to_json` and `BTreeMap.from_json[Key, Val]` encode and decode the list
of key-value pairs.

**[PriorityQueue](../../lib/priority-queue.mo)**, after `use PriorityQueue`, is a min-heap over items with
`Order`. Build one with `new()` and `push(item)`. `peek` gives the smallest item
as an option, and `pop` gives that option and the remaining queue. `size` and
`empty?` describe the queue.

**[Url](../../lib/url.mo)**, after `use Url`, parses absolute RFC 3986 URIs with `Url.parse(text)`.
`to_text` writes the URI with a lowercase scheme. Read its `scheme`, `authority`,
`userinfo`, `host`, `port`, `port_text`, `path`, `query`, and `fragment`.
`host` gives an IPv6 address without brackets. `with_path` and `with_query`
validate a replacement component. `resolve(reference)` and `join(reference)`
resolve relative references, including dot segments, against a base URL.
`Url.percent_encode` escapes all but unreserved characters, and
`percent_decode` checks escapes and UTF-8. `encode_query` and `decode_query`
use ordered name-value pairs. `query_params` retains repeated keys and
`query_param` returns the first value for a key.

**[Path](../../lib/path.mo)**, after `use Path`, works on lexical POSIX paths. `normalize` and
`join` simplify slash, dot and dot-dot components. `parent`, `file_name`,
`stem`, and `extension` inspect components. `with_extension` replaces the
final extension or removes it when the extension is empty. `relative_to`
gives a relative route between compatible roots. `absolute?` tests for a
leading slash. `safe_relative?` rejects absolute paths, NUL, and a normalized
path beginning with `..`. The filesystem capability still checks containment.

**[Cli](../../lib/cli.mo)**, after `use Cli`, builds a named command `spec` with `flag`, `option`,
and `subcommand`. `parse` accepts `--flag`, short names such as `-v`, and
`--option=value` or `--option value`. After `--`, all arguments are positional.
`-h` and `--help` return rendered help for the active command. Otherwise
`Arguments` gives the command path, flags, last value for each option, and the
positional arguments. `value_or_env` can fall back to a caller-provided `Env`.

**[Base64](../../lib/base64.mo)**, after `use Base64`, provides RFC 4648 standard `encode`,
`encode_unpadded`, and `decode`, and URL-safe `encode_url` and `decode_url`.
`encode` pads to a multiple of four characters. `encode_url` omits padding.
Each decoder accepts unpadded input or the correct padding for its alphabet.

**[Csv](../../lib/csv.mo)**, after `use Csv`, reads comma-separated rows with `parse` or with a
custom separator using `parse_with_delimiter`. Quoted fields can contain
newlines and escaped quotes. `parse_records` takes column names from the first
row and checks duplicate names and row widths. `encode` and
`encode_with_delimiter` escape fields and write CRLF record separators.

**[Ndjson](../../lib/ndjson.mo)**, after `use Ndjson`, parses and writes one JSON value per line.
`parse` and `decode_as[T]` skip blank lines and report failures with 1-based
input line numbers. `encode` and `encode_from[T]` put each compact JSON value
on its own line, ending each record with a line feed.

**[Toml](../../lib/toml.mo)**, after `use Toml`, parses TOML 1.0 into scalar, array, and table
variants. The parser limits nesting to 128 levels. `to_json` represents date
and time literals and nonfinite floats as strings. `Toml.decode[T](text)`
uses `T`'s `Json` ability and distinguishes TOML syntax errors from typed
decoding errors.

**[Uuid](../../lib/uuid.mo)**, after `use Uuid`, parses canonical hyphenated UUIDs and exposes
`to_bytes`, `to_text`, `to_ulid`, and `parse_ulid`. `v4(SecureRandom)` and
`v4_from_bytes(bytes)` set the UUIDv4 variant and version bits.
`v7(Clock, SecureRandom)` and `v7_at(time, entropy)` create UUIDv7 values
using millisecond timestamps and ten entropy bytes. `ulid(Clock, SecureRandom)`
combines the same 48-bit timestamp with 80 random bits. Timestamp-based
constructors return `None` for times before the Unix epoch.

**[Regex](../../lib/regex.mo)**, after `use Regex`, compiles a pattern with `Regex.compile`. A pattern
is limited to 65,536 bytes. The engine uses finite-automaton matching and returns
UTF-8 byte offsets. `matches?`, `find`, `find_all`, `captures`, `replace`,
`replace_all`, and `split` work on compiled patterns. Absent captures are `None`.
Replacements insert literal text.

**[Compress](../../lib/compress.mo)**, after `use Compress`, provides `gzip`, `deflate` (zlib framing),
and `zstd_compress`. `gunzip`, `inflate`, and `zstd_decompress` require
`max_bytes` between zero and 16 MiB and return `OutputLimit` before retaining
more decompressed bytes. `tar_pack` and `tar_unpack` read and write USTAR and
PAX archives of regular files, directories, symbolic links, and hard links.
`tar_unpack(bytes, max_bytes)` bounds the total payload including PAX metadata.
Tar entries describe paths and links as data.

**Time and Clock** add `Int.microseconds` (also `microsecond`),
`Duration.in_microseconds`, `Time.unix_micros`, and `Time.from_unix_micros`.
`unix_millis` and `unix_seconds` floor before the epoch.
`from_unix_millis`, `from_unix_seconds`, and
`from_utc(year, month, day, hour, minute, second, micro)` return an option.
The UTC component functions are `year`, `month`, `day`, `hour`, `minute`,
`second`, `microsecond`, and `day_of_week` (Monday = 1).
`Clock.monotonic` returns elapsed duration from that clock's creation.
A fixed test clock starts at zero and advances with `sleep`.

**[Tz](../../lib/tz.mo)**, after `use Tz`, loads an embedded IANA zone with `Tz.named`.
`at(instant)` returns a `ZonedTime` with UTC and civil components, offset,
daylight-saving status, and abbreviation. `resolve_local(civil)` returns
`Unique`, `Ambiguous` with the earlier and later instants, or `Skipped` with
the instants immediately before and after the gap. Use a `Time` constructed
from the local components to pass the civil time. Zone data comes from the binary.

**Crypto signatures and derivation** add `sha512`, `hmac_sha512`, and
`blake3`. `ed25519_public_key` and `ed25519_sign` derive an Ed25519 public key
or signature from a 32-byte seed. `p256_public_key` emits an uncompressed SEC1
key and `p256_sign` emits the deterministic 64-byte ES256 signature.
`ed25519_seed` and `p256_private_key` take a `SecureRandom`.
`hkdf_sha256` and `hkdf_sha512` take input key material, salt, context bytes,
and an output length limited to 255 digest blocks.

**File metadata and directory operations** include `Files.in_memory_bytes`
for binary fixtures and `stat` on `Files` and `ReadFiles`. Metadata contains
kind, size, and modification time. The last path component is inspected
without following a symbolic link. `remove_folder` removes an empty directory.
`remove_all` removes a tree or leaf relative to the capability and removes
symbolic links as entries. `temp_folder(prefix)` creates a mode-0700 folder
under the capability and returns its relative name. `copy(from, to)` reads
in bounded chunks and stages the bytes before renaming the destination.

**Streaming HTTP** gives `open_stream` a 30-second idle timeout and an optional
total deadline. `idle_timeout` and `total_timeout` set the two limits, and
`within` sets both. `keep_alive` enables reuse after a complete HTTP/1.1 response
with a known framing boundary. The pool shares the 64-connection limit.
`follow_redirects` permits up to 64 hops, checks the network capability for
every host, strips credential headers on an origin change, and refuses HTTPS
downgrades. `multipart` builds deterministic SHA-256-derived form boundaries.
`send` and `collect` decode gzip and zlib-encoded deflate inside the response
budget. `next_chunk` yields transfer-decoded bytes.

**Outbound sockets** include `Network.connect_unix(network, files, path, within)`
on Linux. It takes an unrestricted Network and resolves the named socket
beneath Files using the open inode. `Connection.set_timeouts` sets a per-operation
idle timeout and optional total deadline. `Connection.recycle` returns a clean
HTTP connection to its pool at a framing boundary. After `use Websocket` ([Websocket](../../lib/websocket.mo)),
`connect` and `with_headers` open a `ws://` or `wss://` connection and check the
upgrade. `send_text`, `send_bytes`, `ping`, `next`, and `close` handle bounded
messages. Client frames use fresh masks on a real connection and deterministic
masks with a fake peer.

**Binary console and environment** add `write`, `write_error`, `write_bytes`,
`flush`, and `isatty?` on Console. `read_bytes(count)` uses the same buffered
input as `read_line` and returns up to the given count, with empty Bytes at EOF.
`Console.fake_bytes` and `written_bytes` are available in spec code.
`Env.to_map` returns every variable in the capability. Trace recording and
`--to-test` replace values with sensitive names in the map.

**Confined subprocess input** uses `Command.spec(...).with_stdin(bytes)` with
`run_spec` or `spawn_spec`. Spawned processes support bounded writes with
`write_stdin(bytes, within)` and EOF with `close_stdin`. The runtime can
write stdin while draining both output pipes. `with_env` sets explicit
variables and rejects loader-sensitive names, PATH, and TMPDIR.
`allow_workspace_paths` grants paths resolved within the command folder.
`allow_read_path` grants read access to a path resolved through ReadFiles.
Commands take up to 512 arguments and 1 MiB of argument bytes.

**Processes**: `spawn(options, worker)` and `spawn_linked(options, worker)` start isolated processes returning `Result(Pid(T), Process.SpawnError)`. `open_mailbox(capacity)` opens `(Pid(T), Mailbox(T))`, and `max_children(limit)` narrows the child budget. `monitor(inbox, target)`, `demonitor(monitor)`, `link(target)`, `unlink(target)`, `self_id` and `alive?(target)` observe or link processes. `stop_process(target, within)` stops a child within `processes`'s budget (`Process.NotOwner` outside it), and `Processes.simulated(seed)` makes a deterministic test scheduler (section 12.4).

**Pid(T)**: `send(message: T) : Result(Unit, Process.SendError)` enqueues `message` without waiting (`Full`, `Dead` or `TooLarge`), and `send_wait(message: T, within: Duration) : Result(Unit, Process.SendError)` waits up to `within` for space (`SendTimedOut`, `Dead` or `TooLarge`). `alive? : Bool` tests whether the mailbox is open, and `id : ProcessId` returns the owner's process identifier.

**Mailbox(T)**: `receive(within: Duration) : Result(T, Process.ReceiveError)` waits up to `within` for a typed message (`TimedOut` or `Closed`), and `receive_signal(within: Duration) : Result(Process.InboxItem(T), Process.ReceiveError)` also yields `Down` and `Exit` signals. `trap_exits(enabled: Bool) : Result(Unit, Process.ProcessError)` routes linked exits to this mailbox, `len : Int` counts queued items, and `close` closes the mailbox.

**[Process](../../lib/process.mo)** provides `default_options`, `spawn`,
`spawn_linked`, `with_mailbox` and `ask`. Its monitor, link, unlink and
stop_process helpers accept a typed Pid. **[Supervisor](../../lib/supervisor.mo)**,
after `use Supervisor`, builds pure-Mo supervision trees (`OneForOne`,
`OneForAll`, `RestForOne`) with `child`, `spec`, and `start(processes, context, spec)`.
See section 11.4.

**[Task](../../lib/task.mo)**, after `use Task`, runs structured concurrent
tasks on a `Processes` capability with a bounded lifetime. `Task.all` takes
`processes` and a list of zero-argument functions and returns results in input
order. `Task.both` takes `processes` and two functions and returns a pair, and
`Task.race` gives the first completed result or `None` for an empty list.
`Task.map_bounded` takes `processes`, a list, a concurrency bound from 1 to 64,
and a function to apply. Inline task closures may capture shareable capabilities
such as Clock, Files, and Network, and reject single-owner handles such as
Mailbox, Connection, and Command.Process. Workers run in isolated process heaps
and finish or are stopped before their caller returns. Tests pass
`Processes.simulated(seed)` for deterministic scheduling.

**[HttpServer](../../lib/http-server.mo)**: capability-confined HTTP/1.1, TLS, streaming, SSE, and RFC 6455 WebSocket server transport. `HttpServer` is shareable across processes and narrows monotonically with `allow_bind(host, port)`. `HttpServer.listen(http, cfg)` binds a single-owner `HttpServer.Listener`; `listener.accept_spawn(processes, timeout, handler)` accepts one connection and spawns an isolated process owning `HttpServer.Exchange` (enforcing spawn-capture confinement on `handler`). `HttpServer.serve` and `HttpServer.start` / `HttpServer.shutdown` provide pure-Mo accept loops and graceful shutdown. `exchange` supports `request`, `respond`, `body_reader` (`HttpServer.BodyReader`), `start_stream` (`HttpServer.BodyWriter`), `start_sse` (`HttpServer.SseStream`), and `upgrade_ws` (`HttpServer.WebSocket`). Errors use `HttpServer.ServerError` (`BindDenied`, `AddressInUse`, `InvalidTls`, `TooManyConnections`, `BodyTooLarge`, `TimedOut`, `ProtocolError`, `AlreadyResponded`, `ConnectionClosed`, `IoError`) and WebSocket frames use `HttpServer.WsMessage` (`WsText`, `WsBytes`, `WsClosed`). In tests and promises, `HttpServer.fake()` runs the full HTTP/streaming/SSE/WebSocket lifecycle in memory via `open_fake` and `open_fake_ws` with zero sockets under both `mo test` and `mo test --sim`.

**[Web](../../lib/web.mo)**, after `use Web`, provides a pure-Mo context-parameterized web layer on `HttpServer` and `Supervisor` with zero host operations: composable `Web.Router(C)` (`get`, `post`, `put`, `patch`, `delete`, `scope`, `:param` and `*tail` path params, typed path/query parsers, automatic `404` and `405` + `Allow`, `ws` and `sse` routes, `wrap` middleware, `Web.cors`, `ReadFiles`-confined `static_dir` with ETag/`304`/immutable caching, exhaustive error helpers, FastAPI-style `get_json`/`post_json`/`put_json`/`patch_json`/`delete_json` capturing `Json.schema` with OpenAPI 3.1.0 `/openapi.json` + `/docs`, pure zero-socket `Web.handle`, and live `Web.start`/`Web.serve`), supervised `Web.PubSub(Msg)` with automatic dead-subscriber pruning via `Process.monitor`, and supervised ephemeral worker pools (`Web.job_pool_start`).

**[Mcp](../../lib/mcp.mo)**, after `use Mcp`, provides pure-Mo JSON-RPC 2.0 MCP-over-HTTP (`Mcp.server`, `.tool[C, In, Out, Err]`, `.tool_no_args`, `Mcp.handle`, `Mcp.http_handler`) serving `initialize`, `ping`, `tools/list` with `Json.schema` `inputSchema`/`outputSchema`, and `tools/call` with strict `Json.from_json_strict` decoding and `structuredContent`/`isError` results over pure functions, `Sqlite`, or `durable actor` handles with zero sockets in tests.

The first-party Arvo web framework is a separate package, not part of the embedded standard library:
[Arvo.Audit](../../packages/arvo/src/audit.mo),
[Arvo.Auth](../../packages/arvo/src/auth.mo),
[Arvo.Changeset](../../packages/arvo/src/changeset.mo),
[Arvo.Cookie](../../packages/arvo/src/cookie.mo),
[Arvo.Csrf](../../packages/arvo/src/csrf.mo),
[Arvo.Flash](../../packages/arvo/src/flash.mo),
[Arvo.Form](../../packages/arvo/src/form.mo),
[Arvo.Inertia](../../packages/arvo/src/inertia.mo),
[Arvo.Jobs](../../packages/arvo/src/jobs.mo),
[Arvo.Migrations](../../packages/arvo/src/migrations.mo),
[Arvo.Session](../../packages/arvo/src/session.mo),
[Arvo.WebTest](../../packages/arvo/src/web-test.mo).

## 15. What comes later

Live upgrades, including migrating saved state to a changed type, are tools
(`docs/design/upgrades.md`) and change no rule in this reference. Demanding that
a function update its input in place (Phase 8); user-defined
abilities (Phase 9). Phases 8 and 9 change no rule in this reference.

## Appendix A. Errors

Every error has a headline in this reference's words, the code with the exact
spot marked, one reason citing the rule's section, and the fix:

```text
error E0412: a failure is ignored                        shop/orders.mo:14:3

   14 │   files.write_text("orders.txt", report)
      │   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ returns Result(Unit, FileError), and the result is dropped

Mo never drops a failure silently (reference 8.3). Pass it upward, or handle it:

Fix:
   14 │   try files.write_text("orders.txt", report)
```

A code such as `E0412` never changes its meaning. `mo check --json` gives each
error as JSON (section 13.4): its code, headline and reason, the section the
reason cites, the places it marks, as byte offsets and as lines and columns
counted in characters, and its fixes, each one or more text edits applied
together. `mo fix` applies a fix when there is only one. Errors are reported in
source order, without the follow-on errors one mistake causes. There are no
warnings: a problem is an error, or it isn't reported.

## Appendix B. Grammar

The executable grammar, `grammar/mo.y`, is the authority, and this is its
summary. `x*` means zero or more, `x+` one or more, `x?` optional, and `NL` a
line break as section 2.4 defines it.
Sections 11.5, 11.6 and 11.7 fix the order and number of `api` and `actor` clauses.

```text
module      = "module" Path NL ("expose" exposed ("," exposed)* NL)? use* item*
exposed     = name | Name | Name "(" ".." ")"
use         = "use" Path ("as" Name)? ("{" (name | Name) ("," (name | Name))* "}")? NL
item        = function | struct | enum | ability | test | actor | api | name "=" expr NL
ability     = "ability" Name NL ("fn" name "(" params? ")" (":" type)? NL)+ "end" NL
actor       = "durable"? "actor" Name NL ("state" type "=" expr NL | "calls" name ("," name)* NL | "every" expr name NL | promise)* "end" NL
api         = "api" NL api-clause* "end" NL
api-clause  = "port" digits NL | "cors" text NL | "sqlite" name "from" text NL | "actor" name ":" type NL | "static" text "from" text NL | "auth" type "via" (Name ".")? name NL | "job" text (Name ".")? name ("every" expr)? NL | "status" Name ("." Name)? ("(" "_" ("," "_")* ")")? "=" digits NL | "wrap" (Name ".")? name NL | api-route | api-mcp
api-route   = ("get" | "post" | "put" | "patch" | "delete") text (Name ".")? name NL | "scope" text NL (api-route | api-mcp | "wrap" (Name ".")? name NL)* "end" NL
api-mcp     = "mcp" text NL (("tool"? text?) ((Name ".")? Name ".")? name NL)* "end" NL
function    = "fn" name ("[" Name ("," Name)* "]")? "(" params? ")" (":" type)? where? NL (promise | examples)* statement* "end" NL
params      = name ":" type ("," name ":" type)*
where       = "where" Name ":" Name ("." Name)? ("+" Name ("." Name)?)* ("," Name ":" Name ("." Name)? ("+" Name ("." Name)?)*)*
type        = Name ("." Name)? ("(" type ("," type)* ")")?
            | "(" type ("," type)+ ")"
            | "fn" "(" (type ("," type)*)? ")" (":" type)?
struct      = "struct" Name ("(" Name ("," Name)* ")")? NL (name ":" type ("as" text)? NL)+ "end" NL
enum        = "enum" Name ("(" Name ("," Name)* ")")? NL (case NL)+ "end" NL
case        = Name ("as" text)? | Name "(" type ")" ("as" text)? | Name "(" name ":" type ("as" text)? ("," name ":" type ("as" text)?)* ")" ("as" text)?
promise     = "promise" text? ("on" name)? NL (expr NL)+ (("allows" | "forbids") anchor ("," anchor)* NL)* "end" NL
anchor      = name ":" expr
examples    = "examples" NL (expr NL)+ "end" NL
test        = "test" text NL statement* "end" NL
statement   = simple NL
            | "for" binding "in" expr NL statement* "end" NL
            | "while" expr NL statement* "end" NL
simple      = expr | block_if
            | target "=" (expr | block_if) | target ("+=" | "-=") expr | "var" name "=" (expr | block_if)
            | "return" expr? ("if" expr)? | ("break" | "continue") ("if" expr)? | "assert" expr
block_if    = "if" expr NL statement* ("else" "if" expr NL statement*)* ("else" NL statement*)? "end"
expr        = "if" expr ":" expr "else" (":" expr | expr)        # one-line if; "else if" chains
            | expr ("implies" | "or" | "and") expr | "not" expr
            | expr ("==" | "!=" | "<" | "<=" | ">" | ">=") expr | expr "is" pattern
            | expr ".." expr | expr ("+" | "-" | "*" | "/" | "%") expr | ("-" | "try" | "stop") expr
            | expr "." (name | Name | digits) | expr "[" type ("," type)* "]" | expr "(" (arg ("," arg)*)? ")" | expr "with" "{" name ":" expr ("," name ":" expr)* ","? "}"
            | literal | name | Name | "(" expr ")" | "(" expr ("," expr)+ ")"
            | "[" (expr ("," expr)*)? "]" | "{" (expr ":" expr ("," expr ":" expr)*)? "}"
            | "case" expr NL arm (arm | statement)* "end"
            | "fn" "(" (name ("," name)*)? ")" (expr | NL statement*) "end"
literal     = whole | decimal | float | char | byte | text | "true" | "false"
arg         = expr | name ":" expr
arm         = (pattern ("|" pattern)* ("if" expr)? | "else") ":" simple? NL
target      = name ("." name)* | "_" | "(" binding ("," binding)+ ")"
binding     = name | "_" | "(" binding ("," binding)+ ")"
pattern     = "_" | name | literal | "-" number | Name ("." Name)?
            | Name ("." Name)? "(" (pattern | name ":" pattern ("," name ":" pattern)*) ")"
            | "(" pattern ("," pattern)+ ")"
            | "[" (pattern ("," pattern)*)? "]" | "[" (pattern ",")* ".." (name | "_") "]"
```

A function's parameters, a call's arguments, a case's named fields, and
tuples, lists and maps may end with a comma.

Operators, from loosest to tightest. Comparisons, `..` and `implies` don't
chain; the others do, left to right.

| Level | Operators |
| --- | --- |
| 1 | one-line `if ... else ...` |
| 2 | `implies` |
| 3 | `or` |
| 4 | `and` |
| 5 | `not` |
| 6 | `==` `!=` `<` `<=` `>` `>=` `is` |
| 7 | `..` |
| 8 | `+` `-` |
| 9 | `*` `/` `%` |
| 10 | `-` (negation), `try`, and `stop` |
| 11 | `.name`, `.0`, `[T]`, and calls |

## Appendix C. Habits from other languages

| Elsewhere | In Mo | Section |
| --- | --- | --- |
| `items[i]`, `map[key]` | `items.get(i)`, `map.get(key)`, each an `Option` | 3.7, 3.8 |
| `len(x)`, `x.length` | `list.size`; `text.byte_count` or `text.char_count` | 3.4, 14 |
| `null`, `nil`, `None` checks | `Option`: `x or default`, `case`, `is` | 8.1 |
| `throw`, `raise`, `try ... catch` | return `Error(...)`; pass it on with `try`; handle it with `case` | 8.2, 8.3 |
| `unwrap()`, `!` | `case`, with `stop "why it can't happen"` | 8.4 |
| `!x`, `&&`, `\|\|` | `not x`, `and`, `or` | 3.1 |
| `elif`, `elsif` | `else if` | 7.1 |
| `cond ? a : b` | `if cond: a else: b` | 7.1 |
| `match`, `switch`, `=>` | `case`, with arms written `Pattern: ...` | 7.2 |
| `x => ...`, `\|x\| ...`, `lambda x: ...` | `fn(x) ... end` | 5.6 |
| a closure that reads a variable assigned later | copy the value into a name first, `current = count`, or pass it as a parameter | 5.6 |
| `let x`, `const x`, `x := ...` | `x = ...`, or `var x = ...` to assign it again | 6 |
| `list.push(x)`, changing a list in place | `items = items.append(x)`, with `var items` | 3.7, 6.2 |
| `x = x.trim()` on a fixed name | `trimmed = x.trim` | 6.1 |
| `print(x)`, `console.log(x)` | `console.print("#{x}")`, with a `Console` from `main` | 11, 14 |
| `"a" + b` | `"a#{b}"` | 3.4 |
| `x.f()` with no arguments | `x.f` | 5.4 |
| `str(x)`, `x.toString()` | `x.to_text`, or `"#{x}"` inside text | 9.2 |
| `def`, `function`, `func` | `fn name(x: T) : R ... end` | 5.1 |
| `class`, methods, `self` | `struct` or `enum`, with functions in its module | 4, 5.4 |
| `import x`, `export` | `use A.B{x}`, and the `expose` line | 10 |
| `List<T>`, `Vec<T>` | `List(T)` | 9.1 |
| `->` before a result type | `:` | 5.1 |
| `;` | a line break | 2.4 |
