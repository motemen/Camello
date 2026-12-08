# A `qw(...)` written across lines on a line that is itself a continuation is
# placed from that line: its words one level in from it, and a closer on a line
# of its own back at it.
return wantarray
    ? qw(a
        b
    )
    : qw(
        c d
    );
