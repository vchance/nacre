// SPDX-License-Identifier: Apache-2.0
// A library that needs what no program here has, to be refused. Nacre's own.
extern void deflateInit2_(void);

void uses(void)
{
    deflateInit2_();
}
