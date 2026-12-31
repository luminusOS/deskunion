if host_machine.system() == 'android'
    extra_args += '--cfg'
    extra_args += 'android'
    extra_args += '--cfg'
    extra_args += 'linux_android'
elif host_machine.system() == 'linux'
    extra_args += '--cfg'
    extra_args += 'linux'
    extra_args += '--cfg'
    extra_args += 'linux_android'
else
    error('Unsupported OS: @0@'.format(host_machine.system()))
endif
