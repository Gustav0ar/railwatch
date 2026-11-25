# Currency names

`crates/core/src/currencies.tsv` contains the code and name fields from the ISO
4217 data in iso-codes 4.20.1, installed as `/usr/share/iso-codes/json/iso_4217.json`.
Upstream: https://salsa.debian.org/iso-codes-team/iso-codes

Copyright (C) 2004-2006 Alastair McKinstry <mckinstry@computer.org>
Copyright (C) 2005-2009 Tobias Quathamer <toddy@debian.org>
Copyright (C) 2007 Christian Perrier <bubulle@debian.org>

The data is distributed under the GNU Lesser General Public License, version 2.1
or later. See [the license](LGPL-2.1.txt). The upstream JSON was reduced to two
tab-separated fields; currency names and codes were not changed.
