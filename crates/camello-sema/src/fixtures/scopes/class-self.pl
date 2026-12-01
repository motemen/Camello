# The `class` feature binds `$self` in a `method` and an `ADJUST` block
# without the code declaring it, and a closure inside one sees it.
use v5.38;
use experimental 'class';

class Counter {
    field $count = 0;
    ADJUST { $self->reset }
    method reset () { $count = 0 }
    method get { $self->peek }
    method peek () {
        return $count;
    }
    method closure () { my $s = sub { $self }; $s }
}

class Statement;
method a () { return $self->b }
method b () { 1 }

# A plain sub has no invocant, in a class or out of one.
sub plain { return $self }   #~ error undeclared-variable: `$self`
1;
