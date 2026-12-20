"Deliver a message to everyone except the excluded players.";
{message, ?exclude = {}} = args;
for person in (player.location.contents)
    if (!(person in exclude))
        person:tell(player.name, " says, ", message);
    endif
endfor
