#!/usr/bin/perl
# Builds target/release/hixide for the launcher script. It holds an exclusive
# lock on target/.hixide-build.lock while it decides whether a build is needed
# and while cargo runs. On a terminal, standard error shows one animated status
# line: what is compiling, why, and how long it is likely to take. A launcher
# that waits more than a second for another launcher's lock shows that
# launcher's status instead.
#
# Usage: perl build.pl DIR LAUNCHER CARGO
#
# DIR is the hixide checkout, LAUNCHER the launcher script (which lists the
# reasons to build when HIXIDE_LIST_CHANGES is its parent's process ID), and
# CARGO the cargo binary.

use strict;
use warnings;
use utf8;
use Fcntl qw(:flock);
use File::Basename qw(dirname);
use IO::Select;
use POSIX ();
use Time::HiRes qw(time sleep utime);

my ($dir, $launcher, $cargo) = @ARGV;
my $target = "$dir/target";
my $lock_path = "$target/.hixide-build.lock";
my $status_path = "$target/.hixide-build.status";
my $stats_path = "$target/.hixide-build.stats";
my $stamp_path = "$target/release/.hixide.stamp";

my $LOCK_NOTICE_SECONDS = 1;
my $BAR_CELLS = 24;
my @SPINNER = qw(⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏);
my @GRADIENT = (51, 45, 39, 33, 63, 99, 135, 171, 207, 213);

binmode STDERR, ':encoding(UTF-8)';
STDERR->autoflush(1);
my $tty = -t STDERR && ($ENV{TERM} // '') ne 'dumb';
# The colored variant of each segment has colors unless NO_COLOR is set, even
# off a terminal, because launchers waiting on a terminal show it. Only a
# terminal gets colors drawn, though.
my $paint = !length($ENV{NO_COLOR} // '');
my $color = $tty && $paint;
my $frame_seconds = $tty ? 1 / 12 : 0.5;

# Terminal output.

my $drawn = 0;

sub sgr {
  my ($codes, $text) = @_;
  return $paint && length $text ? "\e[${codes}m$text\e[0m" : $text;
}

# A segment is a pair of the same text without and with color. Joined, the
# plain text reads as a list and the colored text as columns.
sub seg { my ($codes, $text) = @_; return [$text, sgr($codes, $text)] }

sub join_segs {
  my @segs = @_;
  return [map { my $i = $_; join $i ? '  ' : ', ', grep { length } map { $_->[$i] } @segs } 0, 1];
}

sub clock {
  my $s = int(shift);
  return $s >= 3600
    ? sprintf('%d:%02d:%02d', $s / 3600, $s / 60 % 60, $s % 60)
    : sprintf('%d:%02d', $s / 60, $s % 60);
}

# A bar that is FRACTION full, with a highlight sweeping along the filled part,
# or a segment sliding back and forth when FRACTION is undefined. The bar is
# drawn only on a terminal, so the plain text is empty.
sub bar {
  my ($fraction, $t) = @_;
  my @cells;
  my $track = sgr('38;5;238', $paint ? '━' : '─');
  my $hue = sub { $GRADIENT[int($_[0] * @GRADIENT / $BAR_CELLS)] };
  if (defined $fraction) {
    my $halves = int($fraction * $BAR_CELLS * 2 + 0.5);
    my ($full, $half) = (int($halves / 2), $halves % 2);
    my $shine = int($t * 18) % ($BAR_CELLS + 10);
    for my $i (0 .. $BAR_CELLS - 1) {
      my $glow = abs($i - $shine);
      my $fg = $glow == 0 ? 231 : $glow == 1 ? 195 : $hue->($i);
      push @cells,
          $i < $full ? sgr("38;5;$fg", '━')
        : $i == $full && $half ? sgr('38;5;' . $hue->($i), '╸')
        : $track;
    }
  } else {
    my $span = $BAR_CELLS - 6;
    my $at = int($t * 16) % (2 * $span);
    $at = 2 * $span - $at if $at > $span;
    push @cells, $_ >= $at && $_ < $at + 6 ? sgr('38;5;' . $hue->($_), '━') : $track
      for 0 .. $BAR_CELLS - 1;
  }
  return ['', join('', @cells)];
}

# The TIOCGWINSZ request number differs between Linux and macOS (and the BSDs).
sub columns {
  my $size = "\0" x 8;
  my $request = $^O eq 'linux' ? 0x5413 : 0x40087468;
  return 80 unless ioctl(STDERR, $request, $size);
  return (unpack 'S2', $size)[1] || 80;
}

# Cuts TEXT down to WIDTH visible characters, keeping escape sequences intact.
sub fit {
  my ($text, $width) = @_;
  (my $visible = $text) =~ s/\e\[[0-9;?]*[A-Za-z]//g;
  return $text if length $visible <= $width;
  my ($out, $used) = ('', 0);
  for my $token ($text =~ /(\e\[[0-9;?]*[A-Za-z]|.)/gs) {
    if ($token =~ /^\e/) { $out .= $token; next }
    last if $used == $width - 1;
    $out .= $token;
    $used++;
  }
  return $out . '…' . ($color ? "\e[0m" : '');
}

sub draw {
  my ($t, $body) = @_;
  my $hue = $GRADIENT[int($t * 6) % @GRADIENT];
  my $line = sgr("1;38;5;$hue", $SPINNER[int($t * 12) % @SPINNER]) . ' ' . sgr('1', 'hixide') . '  ' . $body;
  $line =~ s/\e\[[0-9;]*m//g unless $color;
  print STDERR ($drawn ? '' : "\e[?25l") . "\r" . fit($line, columns() - 1) . "\e[K";
  $drawn = 1;
}

sub clear_line {
  print STDERR "\r\e[K\e[?25h" if $drawn;
  $drawn = 0;
}

# The status file tells launchers waiting for the lock what the holder is
# doing: the holder's process ID, then its status line without and with color.

my $published = '';

sub publish {
  my ($body) = @_;
  return if $body->[1] eq $published;
  $published = $body->[1];
  my $temporary = "$status_path.$$";
  open my $fh, '>:encoding(UTF-8)', $temporary or return;
  print $fh "$$\n$body->[0]\n$body->[1]\n";
  close $fh;
  rename $temporary, $status_path;
}

sub read_status {
  open my $fh, '<:encoding(UTF-8)', $status_path or return;
  chomp(my @lines = <$fh>);
  return unless @lines >= 3 && $lines[0] =~ /^\d+$/ && kill(0, $lines[0]);
  return @lines[0 .. 2];
}

# Signals that end the process first restore the terminal, remove the status
# file, and pass the signal on to the child processes. A stop request restores
# the terminal and then stops the process; the next frame after it continues
# hides the cursor again.

my @children;

for my $signal (qw(INT TERM HUP QUIT)) {
  $SIG{$signal} = sub {
    clear_line();
    unlink $status_path if length $published;
    kill $signal => @children;
    $SIG{$signal} = 'DEFAULT';
    kill $signal => $$;
  };
}
$SIG{TSTP} = sub {
  clear_line();
  kill STOP => $$;
};

# Starts COMMAND with standard input from /dev/null and returns its process ID
# and handles reading its standard output and standard error.
sub spawn {
  my (@command) = @_;
  pipe my $out_read, my $out_write or die "hixide: pipe: $!\n";
  pipe my $err_read, my $err_write or die "hixide: pipe: $!\n";
  my $pid = fork // die "hixide: fork: $!\n";
  if (!$pid) {
    open STDIN, '<', '/dev/null';
    open STDOUT, '>&', $out_write;
    open STDERR, '>&', $err_write;
    { no warnings 'exec'; exec { $command[0] } @command }
    print STDERR "hixide: cannot run $command[0]: $!\n";
    POSIX::_exit(127);
  }
  close $out_write;
  close $err_write;
  push @children, $pid;
  return ($pid, $out_read, $err_read);
}

# Waits for the child process PID to exit and returns its wait status.
sub reap {
  my ($pid) = @_;
  waitpid $pid, 0;
  my $status = $?;
  @children = grep { $_ != $pid } @children;
  return $status;
}

# Passes each line read from the handles in HANDLERS (a map from file number
# to a pair of handle and line handler) to its handler until every handle
# reaches end of file. Meanwhile it calls TICK with the time, first at once
# and then after however many seconds each call returns, or never again once
# a call returns undef.
sub pump {
  my ($handlers, $tick) = @_;
  my %pending;
  my $select = IO::Select->new(map { $_->[0] } values %$handlers);
  my $next_tick = time;
  while ($select->count) {
    my $wait = defined $next_tick ? $next_tick - time : undef;
    for my $fh ($select->can_read(defined $wait && $wait < 0 ? 0 : $wait)) {
      my ($key, $chunk) = (fileno $fh);
      my $eof = !sysread($fh, $chunk, 65536);
      $pending{$key} .= $eof ? "\n" : $chunk;
      while ($pending{$key} =~ s/^([^\n]*)\n//) {
        my $line = $1;
        utf8::decode($line);
        $handlers->{$key}[1]->($line) if !$eof || length $line;
      }
      $select->remove($fh) if $eof;
    }
    my $now = time;
    next if !defined $next_tick || $now < $next_tick;
    my $delay = $tick->($now);
    $next_tick = defined $delay ? $now + $delay : undef;
  }
}

# Waiting for the lock. A child process blocks until it holds the lock on the
# open file it shares with this process, then exits, leaving the lock with this
# process. The pipe from the child reaches end of file when it exits.

sub wait_for_lock {
  my ($lock) = @_;
  my $start = time;
  pipe my $done, my $done_write or die "hixide: pipe: $!\n";
  my $locker = fork // die "hixide: fork: $!\n";
  if (!$locker) {
    close $done;
    flock($lock, LOCK_EX) and POSIX::_exit(0);
    print STDERR "hixide: lock $lock_path: $!\n";
    POSIX::_exit(1);
  }
  close $done_write;
  push @children, $locker;
  pump({ fileno($done) => [$done, sub {}] }, sub {
    my ($now) = @_;
    my $early = $start + $LOCK_NOTICE_SECONDS - $now;
    return $early if $early > 0;
    my ($pid, $plain, $colored) = read_status();
    if (!$tty) {
      print STDERR defined $pid
        ? "hixide: waiting for process $pid to finish building hixide ($plain)\n"
        : "hixide: waiting for another launcher to finish building hixide\n";
      return undef;
    }
    my $waiting = seg('1', 'waiting ' . clock($now - $start));
    draw($now, join_segs(
      defined $pid
        ? ($waiting, seg('38;5;245', "for process $pid"), ['', $colored])
        : ($waiting, seg('38;5;245', 'for another launcher to finish building hixide')),
    )->[1]);
    return $frame_seconds;
  });
  my $status = reap($locker);
  clear_line();
  exit 1 if $status;
}

# Building.

sub read_stats {
  my %stats;
  open my $fh, '<', $stats_path or return %stats;
  while (<$fh>) { $stats{$1} = $2 if /^(\w+)=(\d+(?:\.\d+)?)$/ }
  return %stats;
}

sub write_stats {
  my (%stats) = @_;
  open my $fh, '>', "$stats_path.$$" or return;
  print $fh "$_=$stats{$_}\n" for sort keys %stats;
  close $fh;
  rename "$stats_path.$$", $stats_path;
}

# The reasons arrive decoded from UTF-8, while DIR is still bytes.
sub describe_reasons {
  my @reasons = @_;
  my $prefix = $dir;
  utf8::decode($prefix);
  my @paths = map { m{^\Q$prefix\E/(.*)} ? $1 : () } @reasons;
  return $reasons[0] unless @paths;
  return @paths == 1 ? "$paths[0] changed" : sprintf('%s and %d more changed', $paths[0], @paths - 1);
}

sub package_name {
  my ($id) = @_;
  return $1 if $id =~ /#([^@#]+)@/;
  return $1 if $id =~ m{([^/#]+)#[^#]*$};
  return (split ' ', $id)[0];
}

sub build {
  my ($why) = @_;
  my %stats = read_stats();
  my $start = time;
  my ($units, $hixide_at, $blocked) = (0, undef, undef);
  my @compiling;
  my @log;

  my $body = sub {
    my ($now) = @_;
    my $elapsed = $now - $start;
    my $reason = seg('38;5;245', $why);
    return join_segs(seg('1', $blocked), seg('38;5;250', clock($elapsed)), $reason)
      if defined $blocked;
    if (defined $hixide_at) {
      my $expected = $stats{hixide_seconds};
      my $fraction = $expected ? ($now - $hixide_at) / $expected : undef;
      $fraction = 0.99 if defined $fraction && $fraction > 0.99;
      return join_segs(
        seg('1', 'compiling hixide'),
        bar($fraction, $now),
        defined $fraction ? seg('1;38;5;255', sprintf('%d%%', $fraction * 100)) : ['', ''],
        seg('38;5;250', clock($elapsed) . ($expected ? ' of ~' . clock($hixide_at - $start + $expected) : '')),
        $reason,
      );
    }
    my $total = $stats{units};
    my $fraction = $total ? $units / $total : undef;
    $fraction = 1 if defined $fraction && $fraction > 1;
    my $more = @compiling > 2 ? ' +' . (@compiling - 2) : '';
    return join_segs(
      seg('1', 'compiling dependencies'),
      bar($fraction, $now),
      seg('1;38;5;255', $total ? "$units/$total" : "$units done"),
      seg('38;5;250', clock($elapsed)),
      seg('38;5;117', join(', ', @compiling[0 .. ($#compiling < 1 ? $#compiling : 1)]) . $more),
      $reason,
    );
  };

  my $handle_stderr = sub {
    my ($line) = @_;
    push @log, $line;
    (my $text = $line) =~ s/\e\[[0-9;]*[A-Za-z]//g;
    if ($text =~ /^\s*Blocking waiting for file lock on (.+)$/) {
      $blocked = "another cargo holds the $1";
      return;
    }
    $blocked = undef;
    if ($text =~ /^\s*Compiling (\S+) v/) {
      if ($1 eq 'hixide') { $hixide_at //= time }
      else { push @compiling, $1 }
    }
  };

  my $handle_stdout = sub {
    my ($line) = @_;
    my ($reason) = $line =~ /^\{"reason":"([^"]*)"/;
    if (!defined $reason) { push @log, $line; return }
    $blocked = undef;
    return unless $reason eq 'compiler-artifact' || $reason eq 'build-script-executed';
    my $package = package_name($line =~ /"package_id":"([^"]*)"/ ? $1 : '');
    return if $package eq 'hixide';
    $units++;
    @compiling = grep { $_ ne $package } @compiling unless $line =~ /"kind":\[[^\]]*"custom-build"/;
  };

  my @command = (
    $cargo, 'build', '--release', '--locked',
    '--message-format=json-render-diagnostics', '--color=' . ($color ? 'always' : 'never'),
    '--manifest-path', "$dir/Cargo.toml", '--target-dir', $target,
  );
  local $ENV{CARGO_TARGET_DIR} = $target;
  local $ENV{PATH} = dirname($cargo) . (length($ENV{PATH} // '') ? ":$ENV{PATH}" : '');

  my ($child, $out_read, $err_read) = spawn(@command);

  if (!$tty) {
    print STDERR "hixide: compiling because $why"
      . ($stats{last_seconds} ? ' (the last build took ' . clock($stats{last_seconds}) . ')' : '')
      . "\n";
  }

  pump({ fileno($out_read) => [$out_read, $handle_stdout], fileno($err_read) => [$err_read, $handle_stderr] },
    sub {
      my ($now) = @_;
      my $current = $body->($now);
      publish($current);
      draw($now, $current->[1]) if $tty;
      return $frame_seconds;
    });
  my $result = reap($child);
  my $end = time;
  clear_line();
  unlink $status_path;
  $published = '';

  if ($result) {
    print STDERR "$_\n" for @log;
    my $code = $result & 127 ? 128 + ($result & 127) : $result >> 8;
    print STDERR "hixide: cargo build failed with exit status $code\n";
    exit $code;
  }

  # Dating the stamp to the start of the build makes any source file saved
  # while cargo ran newer than the stamp, so the next launch builds again.
  open my $stamp, '>', $stamp_path or die "hixide: $stamp_path: $!\n";
  close $stamp;
  utime $start, $start, $stamp_path;
  write_stats(
    %stats,
    units => $units,
    last_seconds => sprintf('%.1f', $end - $start),
    defined $hixide_at ? (hixide_seconds => sprintf('%.1f', $end - $hixide_at)) : (),
  );
}

mkdir $target;
mkdir "$target/release";
open my $lock, '>>', $lock_path or die "hixide: $lock_path: $!\n";
wait_for_lock($lock) unless flock($lock, LOCK_EX | LOCK_NB);

my @reasons = do {
  local $ENV{HIXIDE_LIST_CHANGES} = $$;
  open my $list, '-|', '/bin/sh', '--', $launcher or die "hixide: $launcher: $!\n";
  chomp(my @lines = <$list>);
  utf8::decode($_) for @lines;
  close $list or die "hixide: listing changed sources failed\n";
  @lines;
};
build(describe_reasons(@reasons)) if @reasons;
