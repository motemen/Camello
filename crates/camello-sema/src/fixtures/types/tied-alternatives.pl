# Variables bound from one `Either` shape stay tied: what a condition says of
# one picks the alternatives the others come from (`docs/types.md`, NARROW-10).
use strict;
use warnings;

package Thing;
sub new  { my ($class) = @_; return bless {}, $class }
sub name { 'thing' }

package Err;
sub new  { my ($class) = @_; return bless {}, $class }
sub code { 'E' }

package main;

sub make {
    my ($ok) = @_;
    return (undef, Err->new) unless $ok;
    return (Thing->new, undef);
}

sub use_defined {
    my ($t, $err) = make(1);
    return if defined $err;
    return $t->name;
}

sub use_truthy {
    my ($t, $err) = make(1);
    return $err->code if $err;
    return $t->name;
}

sub use_check_t {
    my ($t, $err) = make(1);
    return $t->name if $t;
    return $err->code;
}

sub use_block {
    my ($t, $err) = make(1);
    if ($err) {
        return $err->code;
    }
    return $t->name;
}

sub use_unless {
    my ($t, $err) = make(1);
    unless (defined $t) {
        return $err->code;
    }
    return $t->name;
}

sub use_unchecked {
    my ($t, undef) = make(1);
    return $t->name;            #~ warning maybe-deref: `$t` may be undefined here
}

# A reassignment unties the variable it assigns.
sub reassigned {
    my ($t, $err) = make(1);
    $err = make_err();
    return if defined $err;
    return $t->name;            #~ warning maybe-deref: `$t` may be undefined here
}

# Returns: Maybe[InstanceOf['Err']]
sub make_err { return undef }

# A check on one side of a branch only picks nothing below it.
sub one_side {
    my ($flag) = @_;
    my ($t, $err) = make(1);
    if ($flag) {
        return if $err;
    }
    return $t->name;            #~ warning maybe-deref: `$t` may be undefined here
}
