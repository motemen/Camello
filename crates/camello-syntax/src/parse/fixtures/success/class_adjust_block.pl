# `ADJUST { ... }` in a class is a phase block, as `BEGIN { ... }` is.
use v5.38;
use experimental 'class';
class Counter {
    field $count = 0;
    ADJUST { $self->reset }
    ADJUST {
        $count++;
    }
    method reset () { $count = 0 }
}
1;
