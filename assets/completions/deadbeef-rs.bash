_deadbeef_rs()
{
    local current previous
    current=${COMP_WORDS[COMP_CWORD]}
    previous=${COMP_WORDS[COMP_CWORD-1]}
    case "$previous" in
        --output)
            mapfile -t COMPREPLY < <(compgen -W 'pipewire alsa null' -- "$current")
            return
            ;;
        --nowplaying-tf|--volume|--seek)
            return
            ;;
    esac
    if [[ $current == -* ]]; then
        local options='--help --version --headless --output --queue --play --pause --play-pause --stop --next --prev --status --nowplaying-tf --volume --seek --raise --quit'
        mapfile -t COMPREPLY < <(compgen -W "$options" -- "$current")
    fi
}

complete -o default -F _deadbeef_rs deadbeef-rs
