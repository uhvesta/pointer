//! Names that stand for something without the project declaring it.

/// What Go's own packages are called.
const GO_PACKAGES: &[&str] = &[
    "adler32", "aes", "ascii85", "asn1", "ast", "atomic", "base32", "base64", "big", "binary",
    "bits", "bufio", "build", "buildinfo", "bytes", "bzip2", "cgi", "cgo", "cipher", "cmp", "cmplx",
    "color", "comment", "constant", "constraint", "context", "cookiejar", "coverage", "crc32",
    "crc64", "crypto", "cryptotest", "csv", "debug", "des", "doc", "draw", "driver", "dsa", "dwarf",
    "ecdh", "ecdsa", "ed25519", "elf", "elliptic", "embed", "encoding", "errors", "exec", "expvar",
    "fcgi", "filepath", "fips140", "flag", "flate", "fmt", "fnv", "format", "fs", "fstest", "gif",
    "gob", "gosym", "gzip", "hash", "heap", "hex", "hkdf", "hmac", "hpke", "html", "http",
    "httptest", "httptrace", "httputil", "image", "importer", "io", "iotest", "ioutil", "iter",
    "jpeg", "json", "jsonrpc", "jsontext", "list", "log", "lzw", "macho", "mail", "maphash", "maps",
    "math", "md5", "metrics", "mime", "mldsa", "mlkem", "mlkemtest", "multipart", "net", "netip",
    "os", "palette", "parse", "parser", "path", "pbkdf2", "pe", "pem", "pkix", "plan9obj", "plugin",
    "png", "pprof", "printer", "quick", "quotedprintable", "race", "rand", "rc4", "reflect",
    "regexp", "ring", "rpc", "rsa", "runtime", "scanner", "sha1", "sha256", "sha3", "sha512",
    "signal", "slices", "slog", "slogtest", "smtp", "sort", "sql", "strconv", "strings", "structs",
    "subtle", "suffixarray", "sync", "synctest", "syntax", "syscall", "syslog", "tabwriter", "tar",
    "template", "testing", "textproto", "time", "tls", "token", "trace", "types", "tzdata",
    "unicode", "unique", "unsafe", "url", "user", "utf16", "utf8", "uuid", "version", "weak",
    "x509", "xml", "zip", "zlib",
];

/// Modules that come with Python.
const PYTHON_MODULES: &[&str] = &[
    "abc", "antigravity", "argparse", "array", "ast", "asyncio", "atexit", "base64", "bdb",
    "binascii", "bisect", "builtins", "bz2", "cProfile", "calendar", "cmath", "cmd", "code",
    "codecs", "codeop", "collections", "colorsys", "compileall", "concurrent", "configparser",
    "contextlib", "contextvars", "copy", "copyreg", "csv", "ctypes", "curses", "dataclasses",
    "datetime", "dbm", "decimal", "difflib", "dis", "doctest", "email", "encodings", "ensurepip",
    "enum", "errno", "faulthandler", "fcntl", "filecmp", "fileinput", "fnmatch", "fractions",
    "ftplib", "functools", "gc", "genericpath", "getopt", "getpass", "gettext", "glob", "graphlib",
    "grp", "gzip", "hashlib", "heapq", "hmac", "html", "http", "idlelib", "imaplib", "importlib",
    "inspect", "io", "ipaddress", "itertools", "json", "keyword", "linecache", "locale", "logging",
    "lzma", "mailbox", "marshal", "math", "mimetypes", "mmap", "modulefinder", "msvcrt",
    "multiprocessing", "netrc", "nt", "ntpath", "nturl2path", "numbers", "opcode", "operator",
    "optparse", "os", "pathlib", "pdb", "pickle", "pickletools", "pkgutil", "platform", "plistlib",
    "poplib", "posix", "posixpath", "pprint", "profile", "pstats", "pty", "pwd", "py_compile",
    "pyclbr", "pydoc", "pydoc_data", "pyexpat", "queue", "quopri", "random", "re", "readline",
    "reprlib", "resource", "rlcompleter", "runpy", "sched", "secrets", "select", "selectors",
    "shelve", "shlex", "shutil", "signal", "site", "smtplib", "socket", "socketserver", "sqlite3",
    "sre_compile", "sre_constants", "sre_parse", "ssl", "stat", "statistics", "string",
    "stringprep", "struct", "subprocess", "symtable", "sys", "sysconfig", "syslog", "tabnanny",
    "tarfile", "tempfile", "termios", "textwrap", "this", "threading", "time", "timeit", "tkinter",
    "token", "tokenize", "tomllib", "trace", "traceback", "tracemalloc", "tty", "turtle",
    "turtledemo", "types", "typing", "unicodedata", "unittest", "urllib", "uuid", "venv",
    "warnings", "wave", "weakref", "webbrowser", "winreg", "winsound", "wsgiref", "xml", "xmlrpc",
    "zipapp", "zipfile", "zipimport", "zlib", "zoneinfo",
];

/// Widely used Python libraries, by the name that code imports. Not every project lists its own.
const PYTHON_LIBRARIES: &[&str] = &[
    "absl", "aiohttp", "airflow", "alembic", "altair", "anthropic", "anyio", "apscheduler", "arrow",
    "asyncpg", "attr", "attrs", "azure", "babel", "bcrypt", "bokeh", "boto3", "botocore", "bottle",
    "bs4", "cachetools", "catboost", "celery", "certifi", "chardet", "charset_normalizer",
    "chromadb", "click", "cloudpickle", "colorama", "confluent_kafka", "cryptography", "cv2",
    "cython", "dash", "dask", "databases", "dateutil", "decouple", "deepdiff", "discord", "distutils", "django",
    "django_filters", "docker", "docutils", "docx", "dotenv", "duckdb", "elasticsearch",
    "email_validator", "environ", "eventlet", "factory", "faiss", "faker", "fastapi", "fastmcp",
    "filelock", "flask", "flask_cors", "flask_login", "flask_migrate", "flask_sqlalchemy", "flax",
    "fsspec", "gensim", "geopandas", "gevent", "git", "github", "gitlab", "google",
    "googleapiclient", "gradio", "grpc", "gunicorn", "h5py", "httpcore", "httplib2", "httpx",
    "huggingface_hub", "humanize", "hypercorn", "hypothesis", "idna", "ijson", "IPython", "imageio",
    "imblearn", "influxdb", "ipywidgets", "isort", "jax", "jinja2", "joblib", "jose", "jsonschema",
    "jwt", "kafka", "keras", "kivy", "kombu", "kubernetes", "langchain", "langchain_core",
    "langchain_openai", "langgraph", "levenshtein", "lightgbm", "litellm", "llama_index", "loguru",
    "lxml", "magic", "mako", "mariadb", "markdown", "markupsafe", "marshmallow", "matplotlib",
    "mcp", "mlflow", "mock", "mongoengine", "more_itertools", "moto", "motor", "msgpack",
    "multidict", "mypy", "mysql", "mysqlclient", "MySQLdb", "nacl", "nats", "neo4j", "networkx",
    "nltk", "nose", "notion_client", "nox", "numba", "numpy", "oauthlib", "ollama", "onnx",
    "onnxruntime", "OpenSSL", "openai", "openpyxl", "opentelemetry", "orjson", "packaging", "pandas",
    "paramiko", "parso", "passlib", "pathspec", "peewee", "pendulum", "pexpect", "pika", "PIL",
    "pinecone", "pkg_resources", "playwright", "plotly", "pluggy", "polars", "prettytable",
    "prometheus_client", "prompt_toolkit", "protobuf", "psutil", "psycopg", "psycopg2", "pyarrow",
    "pyautogui", "pycparser", "pydantic", "pydantic_settings", "pydub", "pygame", "pygments",
    "pyinstaller", "pymongo", "pymysql", "pynput", "pyodbc", "pyparsing", "pypdf", "PyPDF2",
    "PyQt5", "PyQt6", "PySide6", "pyspark", "pytest", "pythoncom", "pytz", "pywintypes",
    "qdrant_client", "rapidfuzz", "ray", "redis", "regex", "reportlab", "requests",
    "rest_framework", "rich", "rq", "ruamel", "s3fs", "sanic", "scipy", "scrapy", "seaborn",
    "selenium", "sentence_transformers", "sentry_sdk", "serial", "setuptools", "shapely",
    "simplejson", "six", "sklearn", "slack_sdk", "slugify", "smbus", "sniffio", "snowflake",
    "socketio", "sortedcontainers", "soupsieve", "spacy", "sqlalchemy", "sqlmodel", "sqlparse",
    "starlette", "statsmodels", "streamlit", "stripe", "structlog", "supabase", "sympy", "tabulate",
    "telegram", "tenacity", "tensorflow", "tiktoken", "tinydb", "tokenizers", "toml", "tomlkit",
    "toolz", "torch", "torchaudio", "torchvision", "tornado", "tox", "tqdm", "transformers", "trio", "trustme",
    "twilio", "twisted", "typer", "typing_extensions", "tzlocal", "ujson", "unidecode", "urllib3",
    "uvicorn", "uvloop", "validators", "virtualenv", "wandb", "watchdog", "watchfiles",
    "weasyprint", "websocket", "websockets", "werkzeug", "wheel", "whoosh", "win32api", "win32con",
    "wrapt", "wtforms", "wx", "xarray", "xgboost", "xlrd", "xlsxwriter", "xmltodict", "yaml",
    "yarl", "yfinance", "zmq", "zope",
];

/// Functions of Python that need no import.
const PYTHON_BUILTINS: &[&str] = &[
    "abs", "aiter", "all", "anext", "any", "ascii", "bin", "bool", "breakpoint", "bytearray",
    "bytes", "callable", "chr", "classmethod", "compile", "complex", "copyright", "credits",
    "delattr", "dict", "dir", "divmod", "enumerate", "eval", "exec", "exit", "filter", "float",
    "format", "frozenset", "getattr", "globals", "hasattr", "hash", "help", "hex", "id", "input",
    "int", "isinstance", "issubclass", "iter", "len", "license", "list", "locals", "map", "max",
    "memoryview", "min", "next", "object", "oct", "open", "ord", "pow", "print", "property", "quit",
    "range", "repr", "reveal_type", "reversed", "round", "set", "setattr", "slice", "sorted",
    "staticmethod", "str", "sum", "super", "tuple", "type", "vars", "zip",
];

/// Functions and types of Go that need no import, as `go doc builtin` lists them.
const GO_BUILTINS: &[&str] = &[
    "any", "append", "bool", "byte", "cap", "clear", "close", "comparable", "complex", "complex128",
    "complex64", "copy", "delete", "error", "float32", "float64", "imag", "int", "int16", "int32",
    "int64", "int8", "len", "make", "max", "min", "new", "panic", "print", "println", "real",
    "recover", "rune", "string", "uint", "uint16", "uint32", "uint64", "uint8", "uintptr",
];

/// Functions that browsers, Node, test runners and frameworks put in reach of any file.
const SCRIPT_GLOBALS: &[&str] = &[
    "$derived", "$effect", "$props", "$state", "addEventListener", "after", "afterAll", "afterEach",
    "alert", "assertType", "atob", "before", "beforeAll", "beforeEach", "bench", "btoa",
    "cancelAnimationFrame", "cancelIdleCallback", "clearImmediate", "clearInterval", "clearTimeout",
    "confirm", "context", "createImageBitmap", "cy", "decodeURI", "decodeURIComponent",
    "defineConfig", "defineEmits", "defineExpose", "defineProps", "defineSlots", "describe",
    "dispatchEvent", "encodeURI", "encodeURIComponent", "escape", "eval", "expect", "expectTypeOf",
    "fetch", "getComputedStyle", "getSelection", "google", "gtag", "importScripts", "isFinite",
    "isNaN", "it", "jest", "jQuery", "matchMedia", "moveBy", "moveTo", "onTestFailed",
    "onTestFinished", "parseFloat", "parseInt", "postMessage", "prompt", "queueMicrotask",
    "removeEventListener", "reportError", "requestAnimationFrame", "requestIdleCallback", "require",
    "resizeBy", "resizeTo", "scroll", "scrollBy", "scrollTo", "setImmediate", "setInterval",
    "setTimeout", "showDirectoryPicker", "showOpenFilePicker", "showSaveFilePicker",
    "structuredClone", "suite", "test", "unescape", "useAsyncData", "useFetch", "useHead",
    "useRoute", "useRouter", "useState", "vi", "withDefaults",
];

/// Functions of Rust that need no `use`.
const RUST_PRELUDE: &[&str] = &[
    "align_of", "align_of_val", "allow", "cfg", "cfg_attr", "deny", "derive", "drop", "expect", "forbid", "repr", "size_of", "size_of_val", "warn",
];

pub fn is_go_package(name: &str) -> bool {
    GO_PACKAGES.contains(&name)
}

pub fn is_python_library(name: &str) -> bool {
    // Python 2 had some in capitals, and those with an underscore are Python's own as well.
    if name.starts_with('_') || name.ends_with("HTTPServer") || ["StringIO", "cStringIO", "urllib2", "urlparse"].contains(&name) {
        return true;
    }
    PYTHON_MODULES.contains(&name) || PYTHON_LIBRARIES.contains(&name)
}

/// Whether `name(…)` works in any file with this extension.
pub fn is_function_everywhere(name: &str, extension: &str) -> bool {
    match extension {
        "py" => PYTHON_BUILTINS.contains(&name) || ["Error", "Exception", "ExceptionGroup", "Exit", "Interrupt", "Iteration", "Warning"].iter().any(|end| name.ends_with(end)),
        "rs" => RUST_PRELUDE.contains(&name),
        "go" => GO_BUILTINS.contains(&name),
        _ => SCRIPT_GLOBALS.contains(&name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_language_brings_along_is_known() {
        let known = [("go", "len cap uintptr error"), ("py", "len SystemExit ExceptionGroup"), ("ts", "addEventListener fetch")];
        for (extension, names) in known {
            for name in names.split(' ') {
                assert!(is_function_everywhere(name, extension), "{name} in {extension}");
            }
        }
        assert!(!is_function_everywhere("lenient", "go"));
    }
}
