project(
    'readcon-db',
    'c',
    version: run_command('scripts/crate_version.py', check: true).stdout().strip(),
    meson_version: '>=1.3.0',
    default_options: [
        'buildtype=debugoptimized',
        'warning_level=3',
        'c_std=c99',
        'b_ndebug=if-release',
    ],
    license: 'MIT',
)

# include/readcon-db.h is hand-written and shipped. cbindgen is not used.
fs = import('fs')
_msproot = meson.project_source_root()
_mbproot = meson.project_build_root()
_incdir = include_directories('include')

if not fs.is_file(_msproot / 'include' / 'readcon-db.h')
    error(
        'missing shipped header include/readcon-db.h',
    )
endif
if not fs.is_file(_msproot / 'include' / 'readcon-db-mpi.h')
    error(
        'missing shipped header include/readcon-db-mpi.h',
    )
endif

cc = meson.get_compiler('c')
cargo_prog = find_program('cargo', required: true)
rustc_prog = find_program('rustc', required: true)
_py = find_program('python3', 'python')
_rv = run_command(rustc_prog, '--version', check: true).stdout().strip().split()
if _rv.length() < 2 or not _rv[1].version_compare('>= 1.91.1')
    error('readcon-db requires rustc >= 1.91.1')
endif

_rust_sys_deps = []
if host_machine.system() == 'linux'
    _rust_sys_deps += [
        dependency('threads'),
        cc.find_library('dl', required: true),
        cc.find_library('m', required: true),
    ]
elif host_machine.system() == 'darwin'
    _rust_sys_deps += [dependency('threads')]
elif host_machine.system() == 'windows'
    _rust_sys_deps += [
        cc.find_library('ws2_32', required: true),
        cc.find_library('userenv', required: true),
        cc.find_library('bcrypt', required: true),
        cc.find_library('ntdll', required: true),
    ]
endif

if host_machine.system() == 'windows'
    _cargo_shared = 'readcon_db.dll'
    _cargo_static = 'readcon_db.lib'
else
    _so = host_machine.system() == 'darwin' ? '.dylib' : '.so'
    _cargo_shared = 'libreadcon_db' + _so
    _cargo_static = 'libreadcon_db.a'
endif

_profile = get_option('buildtype') == 'debug' ? 'debug' : 'release'

_src_rs = run_command(
    _py,
    '-c',
    'from pathlib import Path; print("\\n".join(str(p) for p in sorted(Path("src").rglob("*.rs"))))',
    check: true,
).stdout().strip().split('\n')

readcon_cargo = custom_target(
    'readcon-cargo',
    input: files('Cargo.toml', 'src/lib.rs'),
    depend_files: files('Cargo.lock') + files(_src_rs),
    output: [_cargo_shared, _cargo_static],
    command: [
        _py,
        files('scripts/meson_cargo_build.py'),
        '--cargo', cargo_prog.full_path(),
        '--src-root', _msproot,
        '--target-dir', _mbproot / 'cargo-target',
        '--profile', _profile,
        '--features', 'capi',
        '--extra-features', get_option('cargo_features'),
        '--shared-name', _cargo_shared,
        '--static-name', _cargo_static,
        '--out-shared', '@OUTPUT0@',
        '--out-static', '@OUTPUT1@',
    ],
    build_by_default: true,
    install: true,
    install_dir: [get_option('libdir'), get_option('libdir')],
    # Meson guesses the tag of a .so, not that of a .dylib. An install of the
    # runtime files leaves out a library without a tag.
    install_tag: ['runtime', 'devel'],
)

install_headers(
    'include/readcon-db.h',
    'include/readcon-db-mpi.h',
)

# Static archives travel as linker arguments so Meson does not promote
# installed static consumers to link_whole. A header orders the Cargo
# build without becoming an archive member of those consumers.
_readcon_link_args = []
_readcon_link_with = []
if get_option('default_library') == 'static'
    _readcon_link_args = [readcon_cargo[1].full_path()]
else
    # The shared target carries its runtime search directory to consumers.
    _readcon_link_with = [readcon_cargo[0]]
endif
readcon_link_stub = custom_target(
    'readcon-link-order',
    input: readcon_cargo,
    output: 'readcon_db_link_order.h',
    command: [
        _py,
        '-c',
        'import pathlib, sys; pathlib.Path(sys.argv[1]).write_text("/* orders the readcon-db cargo build before consumers link */" + chr(10))',
        '@OUTPUT@',
    ],
)
readcon_dep = declare_dependency(
    link_args: _readcon_link_args,
    link_with: _readcon_link_with,
    sources: readcon_link_stub,
    dependencies: _rust_sys_deps,
    include_directories: _incdir,
    version: meson.project_version(),
)
meson.override_dependency('readcon-db', readcon_dep)

if get_option('with_tests')
    runtime_consumer = executable(
        'test_runtime_dependency',
        files('tests/meson-wrap/main.c'),
        dependencies: readcon_dep,
    )
    test('runtime-dependency', runtime_consumer, env: {'LD_LIBRARY_PATH': ''})
    test(
        'cargo-tests',
        cargo_prog,
        args: [
            'test',
            '--manifest-path',
            _msproot / 'Cargo.toml',
            '--locked',
            '--features',
            'capi',
        ],
        timeout: 300,
    )
endif


pkg = import('pkgconfig')
pkg.generate(
    name: 'readcon-db',
    filebase: 'readcon-db',
    description: 'Mmap-backed CON frame corpus (LMDB) with C/C++ FFI',
    version: meson.project_version(),
    # Raw `-lfoo` strings do not get `-L${libdir}`; wrap consumers then
    # fail at link with "cannot find -lreadcon_db".
    libraries: ['-L${libdir}', '-lreadcon_db'],
    url: 'https://github.com/lode-org/readcon-db',
)
