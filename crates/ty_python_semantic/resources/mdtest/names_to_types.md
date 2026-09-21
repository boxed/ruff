# Names-to-types mapping

The `[tool.ty.analysis.names-to-types]` table in `pyproject.toml` (or `ty.toml`) declares the
implicit type of names for all source files in the project. Each entry has the form
`name = "fully.qualified.Type"`. An entry behaves as if the user had written the equivalent
annotation `name: Type = ...` on the assignment.

## Basic mapping

```toml
[analysis.names-to-types]
foo = "builtins.int"
```

```py
foo = 1
reveal_type(foo)  # revealed: int

foo = "not an int"  # error: [invalid-assignment]
```

## Mapping uses a user-defined class

```toml
[analysis.names-to-types]
client = "mypkg.client.Client"
```

`mypkg/__init__.py`:

```py
```

`mypkg/client.py`:

```py
class Client:
    pass
```

```py
from mypkg.client import Client

client = Client()
reveal_type(client)  # revealed: Client

client = 1  # error: [invalid-assignment]
```

## Multiple names

```toml
[analysis.names-to-types]
foo = "builtins.int"
bar = "builtins.str"
```

```py
foo = 1
reveal_type(foo)  # revealed: int

bar = "hello"
reveal_type(bar)  # revealed: str

bar = 1  # error: [invalid-assignment]
```

## Explicit annotation in code overrides the mapping

If the source code provides its own annotation for a name, that annotation "wins" over the
`names-to-types` mapping — even when the mapping would have produced a different type.

```toml
[analysis.names-to-types]
foo = "builtins.int"
```

```py
# The explicit annotation makes `foo: str`, even though the mapping says `int`.
foo: str = "hello"

# Subsequent reassignments are checked against `str` (the explicit annotation),
# not against `int` from the mapping.
foo = "still a string"
foo = 1  # error: [invalid-assignment]
```

## Bare name resolves against `builtins`

```toml
[analysis.names-to-types]
n = "int"
```

```py
n = 0
reveal_type(n)  # revealed: int

n = "oops"  # error: [invalid-assignment]
```

## Unannotated parameters use the mapping

An unannotated parameter `def x(foo):` is interpreted as `def x(foo: Foo)` if the mapping has
`foo = "Foo"`. The implicit annotation is visible both inside the function body and at every
call site.

```toml
[analysis.names-to-types]
count = "builtins.int"
```

```py
def take(count):
    reveal_type(count)  # revealed: int

take(5)
take("oops")  # error: [invalid-argument-type]
```

## Explicit parameter annotation overrides the mapping

```toml
[analysis.names-to-types]
count = "builtins.int"
```

```py
def take(count: str):
    reveal_type(count)  # revealed: str

take("ok")
take(5)  # error: [invalid-argument-type]
```

## Lambda parameters also use the mapping

```toml
[analysis.names-to-types]
count = "builtins.int"
```

```py
f = lambda count: count
reveal_type(f(5))  # revealed: int
```

## Attribute access on the project's own class uses the mapping

The mapping overrides whatever the type checker resolved for the attribute, so a project can say
"in this codebase `user` always means our `User`" once.

```toml
[analysis.names-to-types]
user = "builtins.bytes"
```

```py
class Request:
    user: int

req: Request = Request()
# The mapping wins over the class's own declaration.
reveal_type(req.user)  # revealed: bytes
```

## Attribute access on a dynamic receiver uses the mapping

When the receiver has an unknown/dynamic type, the attribute's type is normally `Unknown` too.
Nothing is known about the attribute either way, so the project's convention is the best
information available.

```toml
[analysis.names-to-types]
user = "builtins.str"
```

```py
def handle(request):
    reveal_type(request.user)  # revealed: str
```

## Attribute access on a class from outside the project is not affected

A class the project doesn't own owns its own attributes: `requests.Response.json` is a method, and
a convention that `json` means `dict` must not turn it into one. Use
`[tool.ty.analysis.attribute-types]`, which is keyed by `module.path.Class.attribute`,
to declare an attribute on someone else's class.

```toml
[environment]
python = "/.venv"

[analysis.names-to-types]
json = "builtins.bytes"
```

`/.venv/<path-to-site-packages>/vendorlib.py`:

```py
class Response:
    def json(self) -> int:
        return 1
```

`/src/main.py`:

```py
from vendorlib import Response

def handle(response: Response):
    # The vendor's own declaration wins.
    reveal_type(response.json)  # revealed: bound method Response.json() -> int
```

## The mapping does not invent an attribute a foreign class lacks

```toml
[environment]
python = "/.venv"

[analysis.names-to-types]
user = "builtins.bytes"
```

`/.venv/<path-to-site-packages>/vendorlib.py`:

```py
class Request:
    pass
```

`/src/main.py`:

```py
from vendorlib import Request

def handle(request: Request):
    # error: [unresolved-attribute] "Object of type `Request` has no attribute `user`"
    reveal_type(request.user)  # revealed: Unknown
```

## Variadic parameters are not affected by the mapping

The mapping is intentionally not applied to `*args` / `**kwargs`, since the parameter name there
refers to a tuple / dict rather than a single value.

```toml
[analysis.names-to-types]
args = "builtins.int"
kwargs = "builtins.int"
```

```py
def take(*args, **kwargs):
    reveal_type(args)  # revealed: tuple[Unknown, ...]
    reveal_type(kwargs)  # revealed: dict[str, Unknown]

take(1, 2, key="value")
```

## Imported names are not affected by the mapping

An import binds a name to whatever the imported module exports; the mapping is not an implicit
declaration for that binding.

```toml
[analysis.names-to-types]
path = "builtins.str"
```

`mypkg/__init__.py`:

```py
```

`mypkg/urls.py`:

```py
def path(route: str) -> int:
    return 1

def route(r: str) -> int:
    return 1
```

```py
from mypkg.urls import path
from mypkg.urls import route as path2

reveal_type(path)  # revealed: def path(route: str) -> int
reveal_type(path("x/"))  # revealed: int
reveal_type(path2)  # revealed: def route(r: str) -> int
```

## Function and class definitions are not affected by the mapping

```toml
[analysis.names-to-types]
path = "builtins.str"
handler = "builtins.str"
```

```py
def path(route: str) -> int:
    return 1

class handler:
    pass

reveal_type(path)  # revealed: def path(route: str) -> int
reveal_type(handler)  # revealed: <class 'handler'>
```

## Third-party code is not affected by the mapping

The mapping describes the project's own code, so it must not apply to installed third-party
packages. Django defines `path = partial(_path, ...)` in `django/urls/conf.py`; a project mapping
`path` to `str` would otherwise declare *Django's* `path` as `str`, and every
`from django.urls import path` in the project would import a `str`.

```toml
[environment]
python = "/.venv"

[analysis.names-to-types]
path = "builtins.str"
count = "builtins.str"
```

`/.venv/<path-to-site-packages>/vendorlib.py`:

```py
def make() -> int:
    return 1

path = make()

def takes(count):
    return count
```

`/src/main.py`:

```py
from vendorlib import path, takes

reveal_type(path)  # revealed: int
takes(1)
```

