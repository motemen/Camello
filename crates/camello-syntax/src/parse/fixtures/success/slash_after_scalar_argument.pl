# Division and defined-or vs a match opening an argument.
#
# After a scalar that is the first argument of a call without parentheses, perl
# reads a `/` or `//` as the start of a match only when it is spaced from the
# scalar and glued to what follows: `print $fh /x/` prints whether `$_`
# matches, while `print $n / 2` and `say $x // "d"` divide and default.

# Binary: the scalar is an operand, and there is no filehandle slot.
say $n / 2;
say $n / $m;
print $n/2, "\n";
say $x // "default";
print $x//"default";

# A match: the scalar takes the filehandle slot.
print $fh /x/ ? "m\n" : "n\n";
