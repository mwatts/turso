Turso
=====

Please visit our GitHub for more information:

* https://github.com/tursodatabase/turso

Dependencies
============

This project depends on rustls, rustls-native-certs, and tokio-rustls, distributed by the rustls project:

* License: licenses/bindings/rust/rustls-mit-license.md (MIT License)
* License: licenses/bindings/rust/rustls-native-certs-mit-license.md (MIT License)
* License: licenses/bindings/rust/tokio-rustls-mit-license.md (MIT License)
* Homepage: https://github.com/rustls/rustls
* Homepage: https://github.com/rustls/rustls-native-certs
* Homepage: https://github.com/rustls/tokio-rustls

This project depends on rustls-platform-verifier, distributed by the rustls project:

* License: licenses/serverless/rust/rustls-platform-verifier-mit-license.md (MIT License)
* Homepage: https://github.com/rustls/rustls-platform-verifier

This product depends on Error Prone, distributed by the Error Prone project:

* License: licenses/bindings/java/assertj-license.md (Apache License v2.0)
* Homepage: https://github.com/google/error-prone

This product depends on AssertJ, distributed by the AssertJ authors:

* License: licenses/bindings/java/errorprone-license.md (Apache License v2.0)
* Homepage: https://joel-costigliola.github.io/assertj/

This product depends on logback, distributed by the logback authors:

* License: licenses/bindings/java/logback-license.md (Apache License v2.0)
* Homepage: https://github.com/qos-ch/logback?tab=License-1-ov-file

This product depends on spotless, distributed by the diffplug authors:

* License: licenses/bindings/java/spotless-license.md (Apache License v2.0)
* Homepage: https://github.com/diffplug/spotless


This project depends on ipnetwork, distributed by the ipnetwork project:

* License: licenses/extensions/ipnetwork-apache-license.md (Apache License v2.0)
* License: licenses/extensions/ipnetwork-mit-license.md (MIT License)
* Homepage: https://github.com/achanda/ipnetwork

This project depends on libm, distributed by the rust-lang project:

* License: licenses/extensions/libm-apache-license.md (Apache License v2.0)
* License: licenses/extensions/libm-mit-license.md (MIT License)
* Homepage: https://github.com/rust-lang/libm

This project depends on memchr, distributed by Andrew Gallant:

* License: licenses/core/memchr-mit-license.md (MIT License)
* Homepage: https://github.com/BurntSushi/memchr

This project includes a vendored copy of crossbeam-skiplist (in `core/skiplist`), distributed by the Crossbeam project developers:

* License: licenses/core/crossbeam-skiplist-apache-license.md (Apache License v2.0)
* License: licenses/core/crossbeam-skiplist-mit-license.md (MIT License)
* Homepage: https://github.com/crossbeam-rs/crossbeam

This project depends on anodized, distributed by the Anodized Project Contributors:

* License: licenses/core/anodized-apache-license.md (Apache License v2.0)
* License: licenses/core/anodized-mit-license.md (MIT License)
* Homepage: https://github.com/anodized-rs/anodized

This project depends on pastey, distributed by the pastey authors:

* License: licenses/core/pastey-apache-license.md (Apache License v2.0)
* License: licenses/core/pastey-mit-license.md (MIT License)
* Homepage: https://github.com/AS1100K/pastey

This project depends on tantivy-common, distributed by the Tantivy project authors:

* License: licenses/core/tantivy-common-mit-license.md (MIT License)
* Homepage: https://github.com/quickwit-oss/tantivy

This project depends on windows-sys, distributed by the Microsoft:

* License: licenses/core/windows-apache.license.md (Apache License v2.0)
* License: licenses/core/windows-mit-license.md (MIT License)
* Homepage: https://github.com/microsoft/windows-rs

The sdk-kit build script depends on find-msvc-tools, distributed by the rust-lang project:

* License: licenses/sdk-kit/find-msvc-tools-apache-license.md (Apache License v2.0)
* License: licenses/sdk-kit/find-msvc-tools-mit-license.md (MIT License)
* Homepage: https://github.com/rust-lang/cc-rs

This project depends on SQLAlchemy, distributed by the SQLAlchemy authors:

* License: licenses/bindings/python/sqlalchemy-mit-license.md (MIT License)
* Homepage: https://github.com/sqlalchemy/sqlalchemy

The FTS benchmark depends on pprof, distributed by the TiKV project:

* License: licenses/perf/pprof-apache-license.md (Apache License v2.0)
* Homepage: https://github.com/tikv/pprof-rs

The FTS profiler depends on spin, distributed by the spin-rs authors:

* License: licenses/perf/spin-mit-license.md (MIT License)
* Homepage: https://github.com/mvdnes/spin-rs

The PostgreSQL frontend contains Rust translated from PostgreSQL 18.6 in
postgres/frontend/resolve/, the rules that choose a function from the types of
its arguments:

* License: licenses/postgres-license.md (PostgreSQL License)
* Homepage: https://www.postgresql.org

The PostgreSQL frontend depends on Chumsky, distributed by the Chumsky authors:

* License: licenses/chumsky-mit-license.md (MIT License)
* Homepage: https://codeberg.org/zesterer/chumsky

The generator of the PostgreSQL catalog tables uses prettyplease, distributed
by David Tolnay:

* License: licenses/prettyplease-mit-license.md (MIT License)
* Homepage: https://github.com/dtolnay/prettyplease

The PostgreSQL dump fuzzer uses Hegel, distributed by Antithesis, LLC:

* License: licenses/testing/hegeltest-mit-license.md (MIT License)
* Homepage: https://github.com/hegeldev/hegel-rust

The PostgreSQL dump fuzzer uses comfy-table, distributed by its authors:

* License: licenses/testing/comfy-table-mit-license.md (MIT License)
* Homepage: https://github.com/nukesor/comfy-table

postgres/catalog/upstream/postgres.bki is the file that PostgreSQL's genbki.pl
generates from the catalog data files of the PostgreSQL source tree.
postgres/catalog/upstream/initdb.bki has the rows of the system catalogs of a
cluster that PostgreSQL's initdb made. postgres/catalog/src/generated.rs is
generated from those two files:

* License: licenses/postgres-license.md (PostgreSQL License)
* Homepage: https://www.postgresql.org/

postgres/tz/upstream/tzdata.zi is copied from the src/timezone/data directory
of the PostgreSQL source tree. It is the time zone database of the IANA, which
is in the public domain. postgres/tz/zones.bin is built from it:

* License: licenses/postgres-license.md (PostgreSQL License)
* Homepage: https://www.postgresql.org/

The numeric type in core/numeric/decimal.rs and core/numeric/decimal/ is a
port to Rust of parts of src/backend/utils/adt/numeric.c of PostgreSQL:

* License: licenses/postgres-license.md (PostgreSQL License)
* Homepage: https://www.postgresql.org/

The PostgreSQL frontend vendors the default bool, integer, float, and bytea
text-formatting routines from pgwire 0.36.3 in
postgres/frontend/copy/pgwire_text.rs, with local buffer and API adaptations:

* License: licenses/pgwire-mit-license.md (MIT License)
* Homepage: https://github.com/sunng87/pgwire

The PostgreSQL frontend depends on hex, distributed by its authors:

* License: licenses/hex-mit-license.md (MIT License)
* Homepage: https://github.com/KokaKiwi/rust-hex

The PostgreSQL frontend depends on Ryū, distributed by its authors:

* License: licenses/ryu-boost-license.md (Boost Software License 1.0)
* Homepage: https://github.com/dtolnay/ryu

This project includes a structurally adapted Cypher grammar and parser walker
from Uni, distributed by the Uni contributors:

* License: licenses/graph/uni-db-apache-license.md (Apache License v2.0)
* Source revision: 0812a496c62769b67cf688930750ae384e3de68d
* Homepage: https://github.com/rustic-ai/uni-db

This project includes graph-query fixtures adapted from Grafeo, distributed by
the Grafeo contributors:

* License: licenses/graph/grafeo-apache-license.md (Apache License v2.0)
* Notice: licenses/graph/grafeo-notice.md
* Source revision: 4ebae02f06f8f0cbc57543f74b6ba06f259dbed3
* Homepage: https://github.com/GrafeoDB/grafeo

This project includes graph-query fixtures adapted from Apache AGE, distributed
by the Apache Software Foundation and including portions originally developed
by Bitnine Co., Ltd.:

* License: licenses/graph/apache-age-apache-license.md (Apache License v2.0)
* Notice: licenses/graph/apache-age-notice.md
* Source revision: 6876abcab0a3281eb65a7e2a91238e0b5abfdea7
* Homepage: https://github.com/apache/age

This project includes graph runtime code structurally adapted from pgGraph,
distributed by Evokoa Pte. Ltd.:

* License: licenses/graph/pggraph-apache-license.md (Apache License v2.0)
* Notice: licenses/graph/pggraph-notice.md
* Source revision: d689bcf2b3b52d7f878f61718be69ebcb953affc
* Homepage: https://github.com/Evokoa/pgGraph

This project includes graph-query fixtures adapted from SparrowDB, distributed
by Rich Yaker:

* License: licenses/graph/sparrowdb-mit-license.md (MIT License)
* Source revision: 82d85b7a861dfb2e127452ed89eebbcee74bfef0
* Homepage: https://github.com/ryaker/SparrowDB

This project includes graph-query fixtures adapted from CQLite, distributed by
Tilman Roeder:

* License: licenses/graph/cqlite-mit-license.md (MIT License)
* Source revision: e2b677e8429a4cb0ead087ffbd9195f4f3999819
* Homepage: https://github.com/mwatts/cqlite

This project includes graph-query fixtures behaviorally adapted from Samyama:

* License: licenses/graph/samyama-apache-license.md (Apache License v2.0)
* Source revision: 4520154a65838d2e17a51b91882a99df816365c3
* Homepage: https://github.com/samyama-ai/samyama-graph

The graph conformance testkit depends on gherkin, distributed by the cucumber-rs contributors:

* License: licenses/graph/gherkin-apache-license.md (Apache License v2.0)
* License: licenses/graph/gherkin-mit-license.md (MIT License)
* Homepage: https://github.com/cucumber-rs/gherkin
