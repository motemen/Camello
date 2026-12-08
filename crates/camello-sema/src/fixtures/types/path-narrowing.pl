# A condition that checked an element narrows that element, where the element
# is reached from a variable by constant subscripts (`docs/types.md`, NARROW-9).
use strict;
use warnings;

package Row;
sub new { my ($class) = @_; return bless {}, $class }
sub id  { 1 }
sub clear { }

package main;

# Returns: ArrayRef[InstanceOf['Row']]
sub rows { return [] }

# Returns: HashRef[InstanceOf['Row']]
sub byid { return {} }

# Returns: Dict[row => Maybe[InstanceOf['Row']], deep => HashRef[InstanceOf['Row']]]
sub holder { return {} }

my $top_array = rows();
if ($top_array->[0]) { print $top_array->[0]->id }
print $top_array->[0]->id;      #~ warning maybe-deref: `$top_array->[0]` may be undefined here

my $top_h = byid();
if ($top_h->{x}) { print $top_h->{x}->id }
if (defined $top_h->{x}) { print $top_h->{x}->id }
print $top_h->{x}->id if $top_h->{x};
print $top_h->{x} ? $top_h->{x}->id : 0;
if ($top_h->{y}) {
    print $top_h->{x}->id;      #~ warning maybe-deref: `$top_h->{x}` may be undefined here
}

# `exists` says the key is there, not what it holds.
if (exists $top_h->{x}) {
    print $top_h->{x}->id;      #~ warning maybe-deref: `$top_h->{x}` may be undefined here
}

# A guard narrows what follows it.
sub guarded {
    my $self = holder();
    return unless $self->{row};
    return $self->{row}->id;
}

sub guarded_deep {
    my $self = holder();
    die unless defined $self->{deep}{a};
    return $self->{deep}{a}->id;
}

sub isa_path {
    my $self = holder();
    return $self->{row}->id if $self->{row} && $self->{row}->isa('Row');
    return 0;
}

# An assignment to the path, to a prefix of it, or to the variable, and a
# `delete`, all drop what was known.
sub reassigned {
    my $self = holder();
    return unless $self->{row};
    $self->{row} = undef;
    return $self->{row}->id;    #~ warning maybe-deref: `$self->{row}` may be undefined here
}

sub prefix_reassigned {
    my $h = { inner => byid() };
    return unless $h->{inner}{a};
    $h->{inner} = byid();
    return $h->{inner}{a}->id;  #~ warning maybe-deref: `$h->{inner}{a}` may be undefined here
}

sub variable_reassigned {
    my $h = byid();
    return unless $h->{a};
    $h = byid();
    return $h->{a}->id;         #~ warning maybe-deref: `$h->{a}` may be undefined here
}

sub dynamic_key_reassigned {
    my ($k) = @_;
    my $h = byid();
    return unless $h->{a};
    $h->{$k} = undef;
    return $h->{a}->id;         #~ warning maybe-deref: `$h->{a}` may be undefined here
}

sub sibling_assigned {
    my $h = byid();
    return unless $h->{a};
    $h->{b} = Row->new;
    return $h->{a}->id;
}

sub deleted {
    my $h = byid();
    return unless $h->{a};
    delete $h->{a};
    return $h->{a}->id;         #~ warning maybe-deref: `$h->{a}` may be undefined here
}

sub shifted {
    my $array = rows();
    return unless $array->[0];
    shift @$array;
    return $array->[0]->id;     #~ warning maybe-deref: `$array->[0]` may be undefined here
}

# A call in between keeps what was known: a list, not a theorem (NARROW-6g).
sub called {
    my $self = holder();
    return unless $self->{row};
    $self->{row}->clear;
    return $self->{row}->id;
}

# A path narrowed on one side of a branch only is not narrowed below it.
sub one_side {
    my ($flag) = @_;
    my $h = byid();
    if ($flag) {
        return unless $h->{a};
    }
    else {
        print "no\n";
    }
    return $h->{a}->id;         #~ warning maybe-deref: `$h->{a}` may be undefined here
}

# A variable index forms no path.
sub variable_index {
    my ($i) = @_;
    my $array = rows();
    return unless $array->[$i];
    return $array->[$i]->id;    #~ warning maybe-deref: `$array->[$i]` may be undefined here
}

# A negative integer index is a path too, and a write to any index of an
# array drops what was known of the others: `[0]` and `[-1]` may be one.
sub last_element {
    my $array = rows();
    return unless $array->[-1];
    print $array->[-1]->id;
    $array->[0] = undef;
    return $array->[-1]->id;    #~ warning maybe-deref: `$array->[-1]` may be undefined here
}

# An array that has elements has a first and a last (NARROW-9f).
sub non_empty {
    my $array = rows();
    if (@$array) { print $array->[0]->id, $array->[-1]->id }
    if (@{$array}) { print $array->[0]->id }
    if ($array->@*) { print $array->[0]->id }
    if (!@$array) { print "none\n" } else { print $array->[0]->id }
    while (@$array) { print $array->[0]->id; shift @$array }
    print $array->[0]->id if @$array;
    if (@$array) {
        print $array->[1]->id;  #~ warning maybe-deref: `$array->[1]` may be undefined here
    }
    if (@$array) {
        shift @$array;
        print $array->[0]->id;  #~ warning maybe-deref: `$array->[0]` may be undefined here
    }
    # A count compared is not a truth test of the array.
    if (@$array == 0) {
        print $array->[0]->id;  #~ warning maybe-deref: `$array->[0]` may be undefined here
    }
    return unless @$array;
    return $array->[0]->id;
}
